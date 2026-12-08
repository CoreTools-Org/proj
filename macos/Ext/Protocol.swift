import Foundation

struct Attr {
    var ino: UInt64
    var size: UInt64
    var blocks: UInt64
    var atime: timespec
    var mtime: timespec
    var ctime: timespec
    var crtime: timespec
    var kind: UInt8
    var perm: UInt16
    var nlink: UInt32
    var uid: UInt32
    var gid: UInt32
    var rdev: UInt32
    var flags: UInt32
    var blksize: UInt32
    var ttlMs: UInt64

    static func decode(_ d: inout Decoder) throws -> Attr {
        Attr(
            ino: try d.u64(), size: try d.u64(), blocks: try d.u64(),
            atime: try d.time(), mtime: try d.time(), ctime: try d.time(), crtime: try d.time(),
            kind: try d.u8(), perm: try d.u16(), nlink: try d.u32(), uid: try d.u32(), gid: try d.u32(),
            rdev: try d.u32(), flags: try d.u32(), blksize: try d.u32(), ttlMs: try d.u64())
    }
}

struct Entry {
    var attr: Attr
    var generation: UInt64
    var ttlMs: UInt64

    static func decode(_ d: inout Decoder) throws -> Entry {
        Entry(attr: try Attr.decode(&d), generation: try d.u64(), ttlMs: try d.u64())
    }
}

struct Opened {
    var fh: UInt64
    var flags: UInt32
}

struct Created {
    var entry: Entry
    var opened: Opened
}

struct DirEntry {
    var ino: UInt64
    var nextOffset: UInt64
    var kind: UInt8
    var name: [UInt8]
    var attr: Attr?

    static func decode(_ d: inout Decoder) throws -> DirEntry {
        let ino = try d.u64()
        let next = try d.u64()
        let kind = try d.u8()
        let name = try d.blob()
        var attr: Attr?
        if try d.u8() != 0 { attr = try Attr.decode(&d) }
        return DirEntry(ino: ino, nextOffset: next, kind: kind, name: name, attr: attr)
    }
}

struct DirListing {
    var cursor: UInt64
    var eof: Bool
    var entries: [DirEntry]

    static func decode(_ d: inout Decoder) throws -> DirListing {
        let cursor = try d.u64()
        let eof = try d.u8() != 0
        let count = Int(try d.u32())
        var entries: [DirEntry] = []
        entries.reserveCapacity(min(count, 4096))
        for _ in 0..<count { entries.append(try DirEntry.decode(&d)) }
        return DirListing(cursor: cursor, eof: eof, entries: entries)
    }
}

struct StatFS {
    var blocks: UInt64
    var bfree: UInt64
    var bavail: UInt64
    var files: UInt64
    var ffree: UInt64
    var bsize: UInt32
    var namelen: UInt32
    var frsize: UInt32

    static func decode(_ d: inout Decoder) throws -> StatFS {
        StatFS(
            blocks: try d.u64(), bfree: try d.u64(), bavail: try d.u64(), files: try d.u64(), ffree: try d.u64(),
            bsize: try d.u32(), namelen: try d.u32(), frsize: try d.u32())
    }
}

// an unsolicited frame from proj: something the kernel caches changed behind it
enum Notification {
    case invalidateItem(seq: UInt32, ino: UInt64)
    case invalidateEntry(seq: UInt32, parent: UInt64, name: [UInt8])
    case delete(seq: UInt32, parent: UInt64, child: UInt64, name: [UInt8])
    case unknown(seq: UInt32)

    var seq: UInt32 {
        switch self {
        case .invalidateItem(let seq, _), .invalidateEntry(let seq, _, _), .delete(let seq, _, _, _), .unknown(let seq):
            return seq
        }
    }

    // fskit can only drop an item's whole cache, so the byte range proj names is read and not used
    static func decode(kind: Int32, _ d: inout Decoder) throws -> Notification {
        let seq = try d.u32()
        switch kind {
        case 1:
            let ino = try d.u64()
            _ = try d.i64()
            _ = try d.i64()
            return .invalidateItem(seq: seq, ino: ino)
        case 2:
            return .invalidateEntry(seq: seq, parent: try d.u64(), name: try d.blob())
        case 3:
            return .delete(seq: seq, parent: try d.u64(), child: try d.u64(), name: try d.blob())
        default:
            return .unknown(seq: seq)
        }
    }
}

enum TimeKind: UInt8 {
    case unset = 0, given = 1, now = 2
}

struct SetAttr {
    static let mode: UInt32 = 1
    static let uid: UInt32 = 2
    static let gid: UInt32 = 4
    static let size: UInt32 = 8
    static let atime: UInt32 = 16
    static let mtime: UInt32 = 32
    static let crtime: UInt32 = 64
    static let flags: UInt32 = 128

    var valid: UInt32 = 0
    var mode: UInt32 = 0
    var uid: UInt32 = 0
    var gid: UInt32 = 0
    var size: UInt64 = 0
    var atimeKind = TimeKind.unset
    var atime = timespec()
    var mtimeKind = TimeKind.unset
    var mtime = timespec()
    var crtime = timespec()
    var flags: UInt32 = 0
}

extension Transport {
    private func ino(_ v: UInt64) -> Encoder {
        var e = Encoder()
        e.u64(v)
        return e
    }

    func initialize(reply: @escaping Reply<UInt32>) {
        call(.initialize, .current, Encoder(), decode: { try $0.u32() }, reply: reply)
    }

    func lookup(parent: UInt64, name: Data, _ who: Caller, reply: @escaping Reply<Entry>) {
        var e = ino(parent)
        e.blob(name)
        call(.lookup, who, e, decode: Entry.decode) { result in
            // ino 0 is a fuse negative entry: a miss, which fskit only understands as ENOENT
            if case .success(let entry) = result, entry.attr.ino == 0 {
                reply(.failure(POSIXFailure(code: ENOENT)))
            } else {
                reply(result)
            }
        }
    }

    func forget(ino: UInt64, count: UInt64) {
        var e = Encoder()
        e.u64(ino)
        e.u64(count)
        post(.forget, .current, e)
    }

    func getattr(ino: UInt64, fh: UInt64, _ who: Caller, reply: @escaping Reply<Attr>) {
        var e = self.ino(ino)
        e.u64(fh)
        call(.getattr, who, e, decode: Attr.decode, reply: reply)
    }

    func setattr(ino: UInt64, fh: UInt64, _ s: SetAttr, _ who: Caller, reply: @escaping Reply<Attr>) {
        var e = self.ino(ino)
        e.u64(fh)
        e.u32(s.valid)
        e.u32(s.mode)
        e.u32(s.uid)
        e.u32(s.gid)
        e.u64(s.size)
        // only a given time carries a value; UTIME_NOW in tv_nsec is not a wire nanosecond count
        e.u8(s.atimeKind.rawValue)
        e.time(s.atimeKind == .given ? s.atime : timespec())
        e.u8(s.mtimeKind.rawValue)
        e.time(s.mtimeKind == .given ? s.mtime : timespec())
        e.time(s.crtime)
        e.u32(s.flags)
        call(.setattr, who, e, decode: Attr.decode, reply: reply)
    }

    func readlink(ino: UInt64, _ who: Caller, reply: @escaping Reply<[UInt8]>) {
        call(.readlink, who, self.ino(ino), decode: { try $0.blob() }, reply: reply)
    }

    func mkdir(parent: UInt64, name: Data, mode: UInt32, umask: UInt32, _ who: Caller, reply: @escaping Reply<Entry>) {
        var e = ino(parent)
        e.blob(name)
        e.u32(mode)
        e.u32(umask)
        call(.mkdir, who, e, decode: Entry.decode, reply: reply)
    }

    func unlink(parent: UInt64, name: Data, _ who: Caller, reply: @escaping Reply<Void>) {
        var e = ino(parent)
        e.blob(name)
        call(.unlink, who, e, decode: { _ in }, reply: reply)
    }

    func rmdir(parent: UInt64, name: Data, _ who: Caller, reply: @escaping Reply<Void>) {
        var e = ino(parent)
        e.blob(name)
        call(.rmdir, who, e, decode: { _ in }, reply: reply)
    }

    func symlink(parent: UInt64, name: Data, target: Data, _ who: Caller, reply: @escaping Reply<Entry>) {
        var e = ino(parent)
        e.blob(name)
        e.blob(target)
        call(.symlink, who, e, decode: Entry.decode, reply: reply)
    }

    func rename(parent: UInt64, name: Data, newParent: UInt64, newName: Data, _ who: Caller, reply: @escaping Reply<Void>) {
        var e = ino(parent)
        e.blob(name)
        e.u64(newParent)
        e.blob(newName)
        e.u32(0)
        call(.rename, who, e, decode: { _ in }, reply: reply)
    }

    func link(ino: UInt64, newParent: UInt64, newName: Data, _ who: Caller, reply: @escaping Reply<Entry>) {
        var e = self.ino(ino)
        e.u64(newParent)
        e.blob(newName)
        call(.link, who, e, decode: Entry.decode, reply: reply)
    }

    func open(ino: UInt64, flags: Int32, _ who: Caller, reply: @escaping Reply<Opened>) {
        var e = self.ino(ino)
        e.i32(flags)
        call(.open, who, e, decode: { Opened(fh: try $0.u64(), flags: try $0.u32()) }, reply: reply)
    }

    func read(ino: UInt64, fh: UInt64, offset: UInt64, size: UInt32, _ who: Caller, reply: @escaping Reply<[UInt8]>) {
        var e = self.ino(ino)
        e.u64(fh)
        e.u64(offset)
        e.u32(size)
        call(.read, who, e, decode: { try $0.blob() }, reply: reply)
    }

    func write<C: Collection>(ino: UInt64, fh: UInt64, offset: UInt64, data: C, _ who: Caller, reply: @escaping Reply<UInt32>) where C.Element == UInt8 {
        var e = self.ino(ino)
        e.u64(fh)
        e.u64(offset)
        e.blob(data)
        call(.write, who, e, decode: { try $0.u32() }, reply: reply)
    }

    func flush(ino: UInt64, fh: UInt64, _ who: Caller, reply: @escaping Reply<Void>) {
        var e = self.ino(ino)
        e.u64(fh)
        call(.flush, who, e, decode: { _ in }, reply: reply)
    }

    func release(ino: UInt64, fh: UInt64, flags: Int32) {
        var e = self.ino(ino)
        e.u64(fh)
        e.i32(flags)
        call(.release, .current, e, decode: { _ in }, reply: { _ in })
    }

    func fsync(ino: UInt64, fh: UInt64, dataOnly: Bool, _ who: Caller, reply: @escaping Reply<Void>) {
        var e = self.ino(ino)
        e.u64(fh)
        e.u8(dataOnly ? 1 : 0)
        call(.fsync, who, e, decode: { _ in }, reply: reply)
    }

    func dirlist(ino: UInt64, cursor: UInt64, offset: UInt64, plus: Bool, _ who: Caller, reply: @escaping Reply<DirListing>) {
        var e = self.ino(ino)
        e.u64(cursor)
        e.u64(offset)
        e.u8(plus ? 1 : 0)
        call(.dirlist, who, e, decode: DirListing.decode, reply: reply)
    }

    func dirdone(ino: UInt64, cursor: UInt64) {
        var e = self.ino(ino)
        e.u64(cursor)
        call(.dirdone, .current, e, decode: { _ in }, reply: { _ in })
    }

    func statfs(ino: UInt64, reply: @escaping Reply<StatFS>) {
        call(.statfs, .current, self.ino(ino), decode: StatFS.decode, reply: reply)
    }

    func create(parent: UInt64, name: Data, mode: UInt32, umask: UInt32, flags: Int32, _ who: Caller, reply: @escaping Reply<Created>) {
        var e = ino(parent)
        e.blob(name)
        e.u32(mode)
        e.u32(umask)
        e.i32(flags)
        call(.create, who, e, decode: { Created(entry: try Entry.decode(&$0), opened: Opened(fh: try $0.u64(), flags: try $0.u32())) }, reply: reply)
    }

    func fallocate(ino: UInt64, fh: UInt64, offset: UInt64, length: UInt64, mode: Int32, _ who: Caller, reply: @escaping Reply<Void>) {
        var e = self.ino(ino)
        e.u64(fh)
        e.u64(offset)
        e.u64(length)
        e.i32(mode)
        call(.fallocate, who, e, decode: { _ in }, reply: reply)
    }
}
