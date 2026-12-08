import FSKit
import Foundation

// one fskit enumerateDirectory call. fskit cookies are proj offsets shifted by 2 so cookies 0 and 1 can
// stand for the "." and ".." entries; the fskit verifier carries the proj listing cursor
final class DirectoryEnumeration {
    private static let cookieShift: UInt64 = 2

    private let transport: Transport
    private let dir: ProjItem
    private let wanted: FSItem.GetAttributesRequest?
    private let packer: FSDirectoryEntryPacker
    private let who: Caller
    private let reply: (FSEnumerateDirectoryResult?, (any Error)?) -> Void
    private var cursor: UInt64
    private var offset: UInt64
    private var nextDot: Int
    private var restarted = false

    init(
        transport: Transport, dir: ProjItem, cookie: UInt64, cursor: UInt64, wanted: FSItem.GetAttributesRequest?,
        packer: FSDirectoryEntryPacker, who: Caller, reply: @escaping (FSEnumerateDirectoryResult?, (any Error)?) -> Void
    ) {
        self.transport = transport
        self.dir = dir
        self.wanted = wanted
        self.packer = packer
        self.who = who
        self.reply = reply
        self.cursor = cursor
        if cookie < Self.cookieShift {
            offset = 0
            nextDot = wanted == nil ? Int(cookie) : 2
        } else {
            offset = cookie - Self.cookieShift
            nextDot = 2
        }
    }

    func start() { step() }

    private func step() {
        if cursor != 0, let page = dir.cachedPage(cursor: cursor), let index = page.index(at: offset), index < page.entries.count || page.eof {
            consume(page, from: index)
        } else {
            fetch()
        }
    }

    private func fetch() {
        transport.dirlist(ino: dir.ino, cursor: cursor, offset: offset, plus: wanted != nil, who) { [self] result in
            switch result {
            case .failure(let failure):
                // proj lost a listing that is still being read, which cookies being proj offsets lets us pick up again from the same offset
                if failure.code == ESTALE, cursor != 0, !restarted {
                    restarted = true
                    dir.discardPage(cursor: cursor)
                    cursor = 0
                    fetch()
                } else {
                    fail(failure)
                }
            case .success(let listing):
                cursor = listing.cursor
                let page = DirPage(cursor: listing.cursor, start: offset, entries: listing.entries, eof: listing.eof)
                dir.store(page)
                consume(page, from: 0)
            }
        }
    }

    private func consume(_ page: DirPage, from first: Int) {
        while nextDot < 2 {
            let isSelf = nextDot == 0
            let id = isSelf ? Mapping.fsID(dir.ino) : dir.parentID
            let packed = packer.packEntry(
                name: FSFileName(string: isSelf ? "." : ".."), itemType: .directory, itemID: id,
                nextCookie: FSDirectoryCookie(rawValue: UInt64(nextDot + 1)), attributes: nil)
            guard packed else { return finish() }
            nextDot += 1
        }
        var index = first
        while index < page.entries.count {
            let entry = page.entries[index]
            if !Mapping.isAppleDouble(entry.name) {
                guard pack(entry) else { return finish() }
            }
            offset = entry.nextOffset
            index += 1
        }
        if page.eof {
            // fully consumed, so a later call at the end is answered by proj, not by this cache
            dir.discardPage(cursor: page.cursor)
            finish()
        } else if page.entries.isEmpty {
            finish()
        } else {
            step()
        }
    }

    private func pack(_ entry: DirEntry) -> Bool {
        var attributes: FSItem.Attributes?
        if wanted != nil {
            if let attr = entry.attr {
                attributes = Mapping.attributes(attr, parent: Mapping.fsID(dir.ino), request: wanted)
            } else {
                let a = FSItem.Attributes()
                a.fileID = Mapping.fsID(entry.ino)
                a.type = Mapping.itemType(entry.kind)
                attributes = a
            }
        }
        return packer.packEntry(
            name: FSFileName(data: Data(entry.name)), itemType: Mapping.itemType(entry.kind), itemID: Mapping.fsID(entry.ino),
            nextCookie: FSDirectoryCookie(rawValue: entry.nextOffset + Self.cookieShift), attributes: attributes)
    }

    private func finish() {
        reply(FSEnumerateDirectoryResult(verifier: cursor == 0 ? Mapping.noListingVerifier : cursor), nil)
    }

    private func fail(_ failure: POSIXFailure) {
        let error: any Error = failure.code == ESTALE ? FSError(.invalidDirectoryCookie) : Mapping.error(failure)
        reply(nil, error)
    }
}
