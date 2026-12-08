import FSKit
import Foundation

// splits one fskit read into wire reads no larger than the negotiated size, filling the buffer as each reply arrives
final class ReadJob {
    private static let maxChunk = 1 << 20

    private let transport: Transport
    private let item: ProjItem
    private let file: OpenFile
    private let buffer: FSMutableFileDataBuffer
    private let start: UInt64
    private let want: Int
    private let release: () -> Void
    private let reply: (FSReadFileResult?, (any Error)?) -> Void
    private var done = 0

    init(
        transport: Transport, item: ProjItem, file: OpenFile, buffer: FSMutableFileDataBuffer, start: UInt64, want: Int,
        release: @escaping () -> Void, reply: @escaping (FSReadFileResult?, (any Error)?) -> Void
    ) {
        self.transport = transport
        self.item = item
        self.file = file
        self.buffer = buffer
        self.start = start
        self.want = want
        self.release = release
        self.reply = reply
    }

    func next() {
        let chunk = min(want - done, min(transport.maxWrite, Self.maxChunk))
        transport.read(ino: item.ino, fh: file.fh, offset: start + UInt64(done), size: UInt32(chunk), .current) { [self] result in
            switch result {
            case .failure(let failure):
                complete(failure)
            case .success(let bytes):
                let n = min(bytes.count, chunk)
                copy(bytes, count: n)
                done += n
                if n < chunk || done == want { complete(nil) } else { next() }
            }
        }
    }

    private func copy(_ bytes: [UInt8], count n: Int) {
        guard n > 0 else { return }
        let at = done
        buffer.withUnsafeMutableBytes { dst in
            guard at + n <= dst.count else { return }
            bytes.withUnsafeBytes { src in
                UnsafeMutableRawBufferPointer(rebasing: dst[at..<at + n]).copyMemory(from: UnsafeRawBufferPointer(rebasing: src[0..<n]))
            }
        }
    }

    private func complete(_ failure: POSIXFailure?) {
        release()
        if let failure, done == 0 {
            reply(nil, Mapping.error(failure))
            return
        }
        reply(FSReadFileResult(bytesRead: done, itemAttributes: item.attributes(request: FSReadFileResult.requestedAttributes)), nil)
    }
}

// splits one fskit write into wire writes no larger than the negotiated size
final class WriteJob {
    private let transport: Transport
    private let item: ProjItem
    private let file: OpenFile
    private let contents: Data
    private let start: UInt64
    private let release: () -> Void
    private let reply: (FSWriteFileResult?, (any Error)?) -> Void
    private var done = 0

    init(
        transport: Transport, item: ProjItem, file: OpenFile, contents: Data, start: UInt64,
        release: @escaping () -> Void, reply: @escaping (FSWriteFileResult?, (any Error)?) -> Void
    ) {
        self.transport = transport
        self.item = item
        self.file = file
        self.contents = contents
        self.start = start
        self.release = release
        self.reply = reply
    }

    func next() {
        let chunk = min(contents.count - done, transport.maxWrite)
        let from = contents.startIndex + done
        transport.write(ino: item.ino, fh: file.fh, offset: start + UInt64(done), data: contents[from..<from + chunk], .current) { [self] result in
            switch result {
            case .failure(let failure):
                complete(failure)
            case .success(let written):
                let n = min(Int(written), chunk)
                done += n
                if n < chunk || done == contents.count { complete(nil) } else { next() }
            }
        }
    }

    private func complete(_ failure: POSIXFailure?) {
        release()
        if let failure, done == 0 {
            reply(nil, Mapping.error(failure))
            return
        }
        let end = start + UInt64(done)
        let now = Mapping.now()
        let attr = item.modify { a in
            if end > a.size { a.size = end }
            a.mtime = now
            a.ctime = now
        }
        reply(FSWriteFileResult(bytesWritten: done, itemAttributes: Mapping.attributes(attr, parent: item.parentID), freeSpace: nil), nil)
    }
}
