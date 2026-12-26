import FSKit
import Foundation

// one proj file handle shared by every fskit operation on an item
final class OpenFile {
    let fh: UInt64
    let writable: Bool
    fileprivate var users = 0
    fileprivate var retired = false
    fileprivate var released = false

    init(fh: UInt64, writable: Bool) {
        self.fh = fh
        self.writable = writable
    }

    fileprivate func takeRelease() -> Bool {
        guard retired, users == 0, !released else { return false }
        released = true
        return true
    }
}

struct DirPage {
    let cursor: UInt64
    let start: UInt64
    let entries: [DirEntry]
    let eof: Bool

    // position of the entry that begins at offset, nil when offset is not on an entry boundary
    func index(at offset: UInt64) -> Int? {
        if offset == start { return 0 }
        return entries.firstIndex { $0.nextOffset == offset }.map { $0 + 1 }
    }
}

final class ProjItem: FSItem, @unchecked Sendable {
    let ino: UInt64
    fileprivate var lookups: UInt64 = 0

    private let lock = NSLock()
    private var cachedAttr: Attr
    private var parentIno: UInt64
    private var file: OpenFile?
    private static let cachedListings = 8
    private var pages: [UInt64: DirPage] = [:]
    private var pageOrder: [UInt64] = []
    private var cacheMode: FSVolume.DataCacheMode = .none
    private var coherency: FSVolume.KernelCacheCoherencyType = .noCache

    init(ino: UInt64, attr: Attr, parent: UInt64) {
        self.ino = ino
        self.cachedAttr = attr
        self.parentIno = parent
        super.init()
    }

    var attr: Attr { lock.withLock { cachedAttr } }

    func update(_ attr: Attr) {
        lock.withLock { cachedAttr = attr }
    }

    func modify(_ change: (inout Attr) -> Void) -> Attr {
        lock.withLock {
            change(&cachedAttr)
            return cachedAttr
        }
    }

    var parent: UInt64 {
        get { lock.withLock { parentIno } }
        set { lock.withLock { parentIno = newValue } }
    }

    var parentID: FSItem.Identifier {
        ino == Mapping.rootIno ? .parentOfRoot : Mapping.fsID(parent)
    }

    var isDirectory: Bool { attr.kind == 2 }

    func attributes(request: FSItem.GetAttributesRequest? = nil) -> FSItem.Attributes {
        Mapping.attributes(attr, parent: parentID, request: request)
    }

    // what the kernel was last granted for this item, which an invalidation keeps
    var cacheState: (FSVolume.DataCacheMode, FSVolume.KernelCacheCoherencyType) {
        get { lock.withLock { (cacheMode, coherency) } }
        set { lock.withLock { (cacheMode, coherency) = newValue } }
    }

    // returns a handle with a use taken, or nil when none satisfies the access
    func borrowFile(write: Bool) -> OpenFile? {
        lock.withLock {
            guard let f = file, f.writable || !write else { return nil }
            f.users += 1
            return f
        }
    }

    // installs a freshly opened handle and returns the one to use, with a use taken, and one to release now. a reader's
    // open that ends after a writer's leaves the writer's in place, for its release would end the save
    func install(_ new: OpenFile) -> (use: OpenFile, spare: OpenFile?) {
        lock.withLock {
            if let held = file, held.writable, !new.writable {
                held.users += 1
                return (held, new)
            }
            new.users = 1
            let old = file
            file = new
            guard let old else { return (new, nil) }
            old.retired = true
            return (new, old.takeRelease() ? old : nil)
        }
    }

    // true when the handle is retired and this was its last use
    func returnFile(_ f: OpenFile) -> Bool {
        lock.withLock {
            f.users -= 1
            return f.takeRelease()
        }
    }

    // takes the handle out for a final close, holding a use until returnFile
    func detachFile() -> OpenFile? {
        lock.withLock {
            guard let f = file else { return nil }
            file = nil
            f.retired = true
            f.users += 1
            return f
        }
    }

    func cachedPage(cursor: UInt64) -> DirPage? {
        lock.withLock {
            guard let page = pages[cursor] else { return nil }
            touchPage(cursor)
            return page
        }
    }

    // keeps one page per listing; a full cache gives up the listing used least recently, never everyone's
    func store(_ page: DirPage) {
        lock.withLock {
            if pages[page.cursor] == nil, pages.count >= Self.cachedListings, let oldest = pageOrder.first {
                pages.removeValue(forKey: oldest)
                pageOrder.removeFirst()
            }
            pages[page.cursor] = page
            touchPage(page.cursor)
        }
    }

    func discardPage(cursor: UInt64) {
        lock.withLock {
            pages.removeValue(forKey: cursor)
            pageOrder.removeAll { $0 == cursor }
        }
    }

    // called with the lock held
    private func touchPage(_ cursor: UInt64) {
        pageOrder.removeAll { $0 == cursor }
        pageOrder.append(cursor)
    }

    // listings the peer still holds open
    func openListings() -> [UInt64] {
        lock.withLock { pages.values.filter { !$0.eof }.map(\.cursor) }
    }
}

final class ItemTable: @unchecked Sendable {
    private let lock = NSLock()
    private var items: [UInt64: ProjItem] = [:]

    func root(_ attr: Attr) -> ProjItem {
        lock.withLock {
            if let existing = items[Mapping.rootIno] {
                existing.update(attr)
                return existing
            }
            let item = ProjItem(ino: Mapping.rootIno, attr: attr, parent: Mapping.rootIno)
            items[Mapping.rootIno] = item
            return item
        }
    }

    // counts one lookup against the item, creating it when absent
    func acquire(_ attr: Attr, parent: UInt64, updateParent: Bool = true) -> ProjItem {
        lock.withLock {
            let item: ProjItem
            if let existing = items[attr.ino] {
                existing.update(attr)
                if updateParent { existing.parent = parent }
                item = existing
            } else {
                item = ProjItem(ino: attr.ino, attr: attr, parent: parent)
                items[attr.ino] = item
            }
            item.lookups += 1
            return item
        }
    }

    // nil when fskit still holds references; otherwise the lookup count to forget
    func reclaim(_ item: ProjItem) -> UInt64? {
        lock.withLock {
            var forgotten: UInt64 = 0
            let reclaimed = item.tryReclaim {
                if self.items[item.ino] === item { self.items.removeValue(forKey: item.ino) }
                forgotten = item.lookups
                item.lookups = 0
            }
            return reclaimed ? forgotten : nil
        }
    }

    func item(_ ino: UInt64) -> ProjItem? {
        lock.withLock { items[ino] }
    }

    func snapshot() -> [ProjItem] {
        lock.withLock { Array(items.values) }
    }
}
