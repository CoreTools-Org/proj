import Darwin
import FSKit
import Foundation

struct POSIXFailure: Error {
    let code: Int32
    static let io = POSIXFailure(code: EIO)
}

struct Caller {
    let uid: UInt32
    let gid: UInt32

    static var current: Caller { Caller(uid: getuid(), gid: getgid()) }

    init(uid: UInt32, gid: UInt32) {
        self.uid = uid
        self.gid = gid
    }

    init(_ context: FSContext?) {
        guard let context else {
            self = .current
            return
        }
        self.init(uid: UInt32(truncatingIfNeeded: context.effectiveUserID), gid: UInt32(truncatingIfNeeded: context.effectiveGroupID))
    }
}

enum Op: UInt16 {
    case initialize = 1, lookup, forget, getattr, setattr, readlink, mkdir, unlink, rmdir, symlink, rename, link
    case open, read, write, flush, release, fsync, dirlist, dirdone, statfs, create, fallocate, destroy, notified
}

struct Encoder {
    private(set) var buffer: [UInt8] = []

    mutating func u8(_ v: UInt8) { buffer.append(v) }
    mutating func u16(_ v: UInt16) { put(v) }
    mutating func u32(_ v: UInt32) { put(v) }
    mutating func u64(_ v: UInt64) { put(v) }
    mutating func i32(_ v: Int32) { put(v) }

    mutating func blob<C: Collection>(_ v: C) where C.Element == UInt8 {
        u32(UInt32(v.count))
        buffer.append(contentsOf: v)
    }

    mutating func time(_ t: timespec) {
        put(Int64(t.tv_sec))
        put(UInt32(truncatingIfNeeded: t.tv_nsec))
    }

    private mutating func put<T: FixedWidthInteger>(_ v: T) {
        withUnsafeBytes(of: v.littleEndian) { buffer.append(contentsOf: $0) }
    }
}

struct Decoder {
    struct Truncated: Error {}

    private let buffer: [UInt8]
    private var position = 0

    init(_ buffer: [UInt8]) { self.buffer = buffer }

    mutating func u8() throws -> UInt8 { UInt8(truncatingIfNeeded: try take(1)) }
    mutating func u16() throws -> UInt16 { UInt16(truncatingIfNeeded: try take(2)) }
    mutating func u32() throws -> UInt32 { UInt32(truncatingIfNeeded: try take(4)) }
    mutating func u64() throws -> UInt64 { try take(8) }
    mutating func i32() throws -> Int32 { Int32(bitPattern: try u32()) }
    mutating func i64() throws -> Int64 { Int64(bitPattern: try u64()) }

    mutating func blob() throws -> [UInt8] {
        let n = Int(try u32())
        guard buffer.count - position >= n else { throw Truncated() }
        defer { position += n }
        return Array(buffer[position..<position + n])
    }

    mutating func time() throws -> timespec {
        let sec = Int64(bitPattern: try u64())
        let nsec = try u32()
        return timespec(tv_sec: Int(sec), tv_nsec: Int(nsec))
    }

    private mutating func take(_ n: Int) throws -> UInt64 {
        guard buffer.count - position >= n else { throw Truncated() }
        var v: UInt64 = 0
        for i in 0..<n { v |= UInt64(buffer[position + i]) << UInt64(8 * i) }
        position += n
        return v
    }
}

typealias Reply<T> = (Result<T, POSIXFailure>) -> Void

// request/response transport over the handed-off socket; completions run on the reader thread
final class Transport: @unchecked Sendable {
    static let maxFrame = 64 << 20
    private typealias Completion = (Int32, [UInt8]) -> Void

    private let fd: Int32
    private let lock = NSLock()
    private let writer = DispatchQueue(label: "app.coretools.proj.fskit.writer")
    private var nextID: UInt32 = 1
    private var pending: [UInt32: Completion] = [:]
    private var closed = false
    private var negotiatedMaxWrite: UInt32 = 1 << 20
    private var notificationHandler: ((Notification) -> Void)?

    init(fd: Int32) {
        self.fd = fd
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
    }

    deinit { Darwin.close(fd) }

    var maxWrite: Int { lock.withLock { Int(negotiatedMaxWrite) } }

    func setMaxWrite(_ v: UInt32) {
        guard v > 0 else { return }
        lock.withLock { negotiatedMaxWrite = v }
    }

    func start() {
        let thread = Thread { [self] in readLoop() }
        thread.name = "app.coretools.proj.fskit.reader"
        thread.start()
    }

    func call<T>(_ op: Op, _ who: Caller, _ body: Encoder, decode: @escaping (inout Decoder) throws -> T, reply: @escaping Reply<T>) {
        let completion: Completion = { err, payload in
            if err != 0 {
                reply(.failure(POSIXFailure(code: err)))
                return
            }
            var d = Decoder(payload)
            do {
                reply(.success(try decode(&d)))
            } catch {
                reply(.failure(.io))
            }
        }
        lock.lock()
        if closed {
            lock.unlock()
            completion(EIO, [])
            return
        }
        let id = takeID()
        pending[id] = completion
        lock.unlock()
        enqueue(frame(op, id, who, body))
    }

    func post(_ op: Op, _ who: Caller, _ body: Encoder) {
        lock.lock()
        let id = takeID()
        let isClosed = closed
        lock.unlock()
        if !isClosed { enqueue(frame(op, id, who, body)) }
    }

    // id 0 belongs to proj's notifications, so requests never use it; called with the lock held
    private func takeID() -> UInt32 {
        if nextID == 0 { nextID = 1 }
        let id = nextID
        nextID &+= 1
        return id
    }

    // receives proj's cache notifications on the reader thread; the handler must not block it
    func onNotification(_ handler: @escaping (Notification) -> Void) {
        lock.withLock { notificationHandler = handler }
    }

    func notified(seq: UInt32, errno: Int32) {
        var e = Encoder()
        e.u32(seq)
        e.i32(errno)
        post(.notified, .current, e)
    }

    func shutdown() {
        call(.destroy, .current, Encoder(), decode: { _ in }, reply: { [self] _ in hangup() })
        // a peer that never answers must not keep the socket open
        DispatchQueue.global().asyncAfter(deadline: .now() + 3) { [self] in hangup() }
    }

    func hangup() {
        lock.lock()
        let wasClosed = closed
        closed = true
        let drained = pending
        pending = [:]
        lock.unlock()
        if !wasClosed { Darwin.shutdown(fd, SHUT_RDWR) }
        for completion in drained.values { completion(EIO, []) }
    }

    private func frame(_ op: Op, _ id: UInt32, _ who: Caller, _ body: Encoder) -> [UInt8] {
        var e = Encoder()
        e.u32(UInt32(14 + body.buffer.count))
        e.u32(id)
        e.u16(op.rawValue)
        e.u32(who.uid)
        e.u32(who.gid)
        var out = e.buffer
        out.append(contentsOf: body.buffer)
        return out
    }

    private func enqueue(_ bytes: [UInt8]) {
        writer.async { [self] in
            if !writeAll(bytes) { hangup() }
        }
    }

    private func writeAll(_ bytes: [UInt8]) -> Bool {
        var offset = 0
        while offset < bytes.count {
            let n = bytes.withUnsafeBytes { Darwin.write(fd, $0.baseAddress! + offset, bytes.count - offset) }
            if n < 0 && errno == EINTR { continue }
            if n <= 0 { return false }
            offset += n
        }
        return true
    }

    private func readExactly(_ count: Int) -> [UInt8]? {
        var out = [UInt8](repeating: 0, count: count)
        var offset = 0
        while offset < count {
            let n = out.withUnsafeMutableBytes { Darwin.read(fd, $0.baseAddress! + offset, count - offset) }
            if n < 0 && errno == EINTR { continue }
            if n <= 0 { return nil }
            offset += n
        }
        return out
    }

    private func readLoop() {
        // the thread lives as long as the mount, so what an answer leaves to be freed is freed with it
        while autoreleasepool(invoking: readOne) {}
        hangup()
    }

    // false when the connection is over
    private func readOne() -> Bool {
        guard let head = readExactly(4) else { return false }
        var d = Decoder(head)
        guard let len = try? Int(d.u32()), len >= 8, len <= Transport.maxFrame, let payload = readExactly(len) else { return false }
        var p = Decoder(payload)
        guard let id = try? p.u32(), let err = try? p.i32() else { return false }
        if id == 0 {
            var body = Decoder(Array(payload[8...]))
            guard let note = try? Notification.decode(kind: err, &body) else { return false }
            let handler = lock.withLock { notificationHandler }
            if let handler { handler(note) } else { notified(seq: note.seq, errno: 0) }
            return true
        }
        lock.lock()
        let completion = pending.removeValue(forKey: id)
        lock.unlock()
        completion?(err, Array(payload[8...]))
        return true
    }
}
