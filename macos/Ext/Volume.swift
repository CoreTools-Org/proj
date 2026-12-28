import FSKit
import Foundation

private final class Join: @unchecked Sendable {
    private let lock = NSLock()
    private var remaining: Int
    private var failure: POSIXFailure?
    private let done: (POSIXFailure?) -> Void

    init(count: Int, done: @escaping (POSIXFailure?) -> Void) {
        remaining = count
        self.done = done
    }

    func leave(_ f: POSIXFailure?) {
        lock.lock()
        if failure == nil { failure = f }
        remaining -= 1
        let last = remaining == 0
        let result = failure
        lock.unlock()
        if last { done(result) }
    }
}

// every operation forwards to proj over the transport and completes its reply from the reader thread
final class ProjVolume: FSVolume, FSVolume.Handler, FSVolume.DataCacheHandler, FSVolume.ReadWriteHandler, FSVolume.XattrHandler, FSVolume.PreallocateHandler, @unchecked Sendable {
    private let transport: Transport
    private let items = ItemTable()
    private let lock = NSLock()
    private var stats: StatFS?
    // setCacheState blocks while the kernel calls back into the volume, so it runs off the reader thread, in order
    private let invalidations = DispatchQueue(label: "app.coretools.proj.fskit.invalidate")

    init(transport: Transport, name: String) {
        self.transport = transport
        super.init(volumeID: FSVolume.Identifier(uuid: UUID()), volumeName: FSFileName(string: name))
        transport.onNotification { [weak self, unowned transport] note in
            guard let self else { return transport.notified(seq: note.seq, errno: 0) }
            invalidations.async { self.apply(note) }
        }
    }

    func shutdown() { transport.shutdown() }

    var supportedVolumeCapabilities: FSVolume.SupportedCapabilities {
        let c = FSVolume.SupportedCapabilities()
        c.supportsSymbolicLinks = true
        c.supportsHardLinks = true
        c.supports64BitObjectIDs = true
        c.caseFormat = .sensitive
        return c
    }

    var volumeStatistics: FSStatFSResult {
        let s = FSStatFSResult(fileSystemTypeName: "proj")
        s.blockSize = 4096
        s.ioSize = 1 << 20
        guard let st = lock.withLock({ stats }) else { return s }
        let block = st.frsize != 0 ? st.frsize : st.bsize
        if block != 0 { s.blockSize = Int(block) }
        if st.bsize != 0 { s.ioSize = Int(st.bsize) }
        s.totalBlocks = st.blocks
        s.freeBlocks = st.bfree
        s.availableBlocks = st.bavail
        s.totalFiles = st.files
        s.freeFiles = st.ffree
        return s
    }

    var maximumLinkCount: Int { -1 }
    var maximumFileSizeInBits: Int { 64 }
    var maximumNameLength: Int {
        let n = lock.withLock { stats?.namelen ?? 0 }
        return n == 0 ? 255 : Int(n)
    }
    var restrictsOwnershipChanges: Bool { false }
    var truncatesLongNames: Bool { false }

    private func refreshStats(then done: @escaping () -> Void) {
        transport.statfs(ino: Mapping.rootIno) { [self] result in
            if case .success(let st) = result { lock.withLock { stats = st } }
            done()
        }
    }

    private func resolve(_ item: FSItem) -> ProjItem? { item as? ProjItem }

    private func finish(_ item: ProjItem, _ file: OpenFile) {
        if item.returnFile(file) { transport.release(ino: item.ino, fh: file.fh, flags: 0) }
    }

    private func install(_ item: ProjItem, _ new: OpenFile) -> OpenFile {
        let (file, spare) = item.install(new)
        if let spare { transport.release(ino: item.ino, fh: spare.fh, flags: 0) }
        return file
    }

    private func acquireFile(_ item: ProjItem, write: Bool, _ who: Caller, completion: @escaping Reply<OpenFile>) {
        if let file = item.borrowFile(write: write) {
            completion(.success(file))
            return
        }
        transport.open(ino: item.ino, flags: write ? O_RDWR : O_RDONLY, who) { [self] result in
            switch result {
            case .failure(let failure):
                completion(.failure(failure))
            case .success(let opened):
                completion(.success(install(item, OpenFile(fh: opened.fh, writable: write))))
            }
        }
    }

    private func directoryAttributes(_ dir: ProjItem, _ who: Caller, then done: @escaping (FSItem.Attributes) -> Void) {
        transport.getattr(ino: dir.ino, fh: 0, who) { result in
            if case .success(let attr) = result { dir.update(attr) }
            done(dir.attributes())
        }
    }

    func activateVolume(options: FSTaskOptions, replyHandler: @escaping (FSActivateResult?, (any Error)?) -> Void) {
        transport.getattr(ino: Mapping.rootIno, fh: 0, .current) { [self] result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let attr):
                let root = items.root(attr)
                refreshStats { replyHandler(FSActivateResult(rootItem: root), nil) }
            }
        }
    }

    func deactivateVolume(options: FSDeactivateOptions = [], replyHandler: @escaping ((any Error)?) -> Void) {
        transport.shutdown()
        replyHandler(nil)
    }

    func mount(options: FSTaskOptions, replyHandler: @escaping ((any Error)?) -> Void) { replyHandler(nil) }

    func unmount(replyHandler: @escaping () -> Void) { replyHandler() }

    func synchronize(flags: FSSyncFlags, replyHandler: @escaping ((any Error)?) -> Void) {
        let writable = items.snapshot().compactMap { item in item.borrowFile(write: true).map { (item, $0) } }
        guard !writable.isEmpty else {
            refreshStats { replyHandler(nil) }
            return
        }
        let join = Join(count: writable.count) { [self] failure in
            refreshStats { replyHandler(failure.map(Mapping.error)) }
        }
        for (item, file) in writable {
            transport.fsync(ino: item.ino, fh: file.fh, dataOnly: false, .current) { [self] result in
                finish(item, file)
                join.leave(result.failure)
            }
        }
    }

    func reclaimItem(_ item: FSItem, replyHandler: @escaping ((any Error)?) -> Void) {
        guard let it = resolve(item), let forgotten = items.reclaim(it) else {
            replyHandler(nil)
            return
        }
        if let file = it.detachFile() { finish(it, file) }
        for cursor in it.openListings() { transport.dirdone(ino: it.ino, cursor: cursor) }
        if forgotten > 0 { transport.forget(ino: it.ino, count: forgotten) }
        replyHandler(nil)
    }

    func lookupItem(named name: FSFileName, in directory: FSItem, context: FSContext, replyHandler: @escaping (FSLookupItemResult?, (any Error)?) -> Void) {
        if Mapping.isAppleDouble(name) { return replyHandler(nil, fs_errorForPOSIXError(ENOENT)) }
        guard let dir = resolve(directory) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        transport.lookup(parent: dir.ino, name: name.data, Caller(context)) { [self] result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let entry):
                let item = items.acquire(entry.attr, parent: dir.ino)
                replyHandler(FSLookupItemResult(foundItem: item, itemName: name, itemAttributes: item.attributes()), nil)
            }
        }
    }

    func createItem(named name: FSFileName, type: FSItem.ItemType, in directory: FSItem, attributes: FSItem.SetAttributesRequest, context: FSContext, replyHandler: @escaping (FSCreateItemResult?, (any Error)?) -> Void) {
        if Mapping.isAppleDouble(name) { return replyHandler(nil, fs_errorForPOSIXError(EPERM)) }
        guard let dir = resolve(directory) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        let who = Caller(context)
        let perm: UInt32? = attributes.isValid(.mode) ? attributes.mode & 0o7777 : nil
        let created: Reply<Created> = { [self] result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let made):
                let item = items.acquire(made.entry.attr, parent: dir.ino)
                if perm != nil { attributes.consumedAttributes.insert(.mode) }
                if made.opened.fh != 0 { finish(item, install(item, OpenFile(fh: made.opened.fh, writable: true))) }
                directoryAttributes(dir, who) { dirAttributes in
                    replyHandler(FSCreateItemResult(newItem: item, newItemName: name, newItemAttributes: item.attributes(), directoryAttributes: dirAttributes, freeSpace: nil), nil)
                }
            }
        }
        switch type {
        case .file:
            transport.create(parent: dir.ino, name: name.data, mode: UInt32(S_IFREG) | (perm ?? 0o644), umask: 0, flags: O_RDWR | O_CREAT | O_EXCL, who, reply: created)
        case .directory:
            transport.mkdir(parent: dir.ino, name: name.data, mode: perm ?? 0o755, umask: 0, who) { result in
                created(result.map { Created(entry: $0, opened: Opened(fh: 0, flags: 0)) })
            }
        default:
            replyHandler(nil, fs_errorForPOSIXError(ENOTSUP))
        }
    }

    func createSymbolicLink(named name: FSFileName, in directory: FSItem, attributes: FSItem.SetAttributesRequest, linkContents contents: FSFileName, context: FSContext, replyHandler: @escaping (FSCreateSymlinkResult?, (any Error)?) -> Void) {
        if Mapping.isAppleDouble(name) { return replyHandler(nil, fs_errorForPOSIXError(EPERM)) }
        guard let dir = resolve(directory) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        let who = Caller(context)
        transport.symlink(parent: dir.ino, name: name.data, target: contents.data, who) { [self] result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let entry):
                let item = items.acquire(entry.attr, parent: dir.ino)
                directoryAttributes(dir, who) { dirAttributes in
                    replyHandler(FSCreateSymlinkResult(newItem: item, newItemName: name, newItemAttributes: item.attributes(), directoryAttributes: dirAttributes, freeSpace: nil), nil)
                }
            }
        }
    }

    func createLink(to item: FSItem, named name: FSFileName, in directory: FSItem, context: FSContext, replyHandler: @escaping (FSCreateLinkResult?, (any Error)?) -> Void) {
        if Mapping.isAppleDouble(name) { return replyHandler(nil, fs_errorForPOSIXError(EPERM)) }
        guard let target = resolve(item), let dir = resolve(directory) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        let who = Caller(context)
        transport.link(ino: target.ino, newParent: dir.ino, newName: name.data, who) { [self] result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let entry):
                let linked = items.acquire(entry.attr, parent: dir.ino, updateParent: false)
                directoryAttributes(dir, who) { dirAttributes in
                    replyHandler(FSCreateLinkResult(linkName: name, linkAttributes: linked.attributes(), directoryAttributes: dirAttributes, freeSpace: nil), nil)
                }
            }
        }
    }

    func removeItem(_ item: FSItem, named name: FSFileName, from directory: FSItem, context: FSContext, replyHandler: @escaping (FSRemoveItemResult?, (any Error)?) -> Void) {
        guard let target = resolve(item), let dir = resolve(directory) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        let who = Caller(context)
        let removed: Reply<Void> = { [self] result in
            if let failure = result.failure {
                replyHandler(nil, Mapping.error(failure))
                return
            }
            _ = target.modify { $0.nlink = $0.nlink > 0 ? $0.nlink - 1 : 0 }
            directoryAttributes(dir, who) { dirAttributes in
                replyHandler(FSRemoveItemResult(itemAttributes: target.attributes(), directoryAttributes: dirAttributes, freeSpace: nil), nil)
            }
        }
        if target.isDirectory {
            transport.rmdir(parent: dir.ino, name: name.data, who, reply: removed)
        } else {
            transport.unlink(parent: dir.ino, name: name.data, who, reply: removed)
        }
    }

    func renameItem(_ item: FSItem, inDirectory sourceDirectory: FSItem, named sourceName: FSFileName, to destinationName: FSFileName, inDirectory destinationDirectory: FSItem, overItem: FSItem?, context: FSContext, replyHandler: @escaping (FSRenameItemResult?, (any Error)?) -> Void) {
        if Mapping.isAppleDouble(destinationName) { return replyHandler(nil, fs_errorForPOSIXError(EPERM)) }
        guard let moved = resolve(item), let source = resolve(sourceDirectory), let destination = resolve(destinationDirectory) else {
            return replyHandler(nil, fs_errorForPOSIXError(EINVAL))
        }
        let who = Caller(context)
        transport.rename(parent: source.ino, name: sourceName.data, newParent: destination.ino, newName: destinationName.data, who) { [self] result in
            if let failure = result.failure {
                replyHandler(nil, Mapping.error(failure))
                return
            }
            moved.parent = destination.ino
            var overAttributes: FSItem.Attributes?
            if let over = overItem.flatMap(resolve) {
                _ = over.modify { $0.nlink = $0.nlink > 0 ? $0.nlink - 1 : 0 }
                overAttributes = over.attributes()
            }
            directoryAttributes(source, who) { [self] sourceAttributes in
                let finishWith: (FSItem.Attributes) -> Void = { destinationAttributes in
                    replyHandler(FSRenameItemResult(newName: destinationName, renamedItemAttributes: moved.attributes(), sourceDirectoryAttributes: sourceAttributes, destinationDirectoryAttributes: destinationAttributes, overItemAttributes: overAttributes, freeSpace: nil), nil)
                }
                if destination === source {
                    finishWith(sourceAttributes)
                } else {
                    directoryAttributes(destination, who, then: finishWith)
                }
            }
        }
    }

    func getAttributes(_ desiredAttributes: FSItem.GetAttributesRequest, of item: FSItem, context: FSContext, replyHandler: @escaping (FSGetAttributesResult?, (any Error)?) -> Void) {
        guard let it = resolve(item) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        transport.getattr(ino: it.ino, fh: 0, Caller(context)) { result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let attr):
                it.update(attr)
                replyHandler(FSGetAttributesResult(attributes: it.attributes(request: desiredAttributes)), nil)
            }
        }
    }

    func setAttributes(_ newAttributes: FSItem.SetAttributesRequest, on item: FSItem, context: FSContext, replyHandler: @escaping (FSSetAttributesResult?, (any Error)?) -> Void) {
        guard let it = resolve(item) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        let who = Caller(context)
        var set = SetAttr()
        var consumed: FSItem.Attribute = []
        if newAttributes.isValid(.mode) {
            set.valid |= SetAttr.mode
            set.mode = newAttributes.mode & 0o7777
            consumed.insert(.mode)
        }
        if newAttributes.isValid(.uid) {
            set.valid |= SetAttr.uid
            set.uid = newAttributes.uid
            consumed.insert(.uid)
        }
        if newAttributes.isValid(.gid) {
            set.valid |= SetAttr.gid
            set.gid = newAttributes.gid
            consumed.insert(.gid)
        }
        if newAttributes.isValid(.size) {
            set.valid |= SetAttr.size
            set.size = newAttributes.size
            consumed.insert(.size)
        }
        if newAttributes.isValid(.accessTime), let kind = Self.timeKind(newAttributes.accessTime) {
            set.valid |= SetAttr.atime
            set.atimeKind = kind
            set.atime = newAttributes.accessTime
            consumed.insert(.accessTime)
        }
        if newAttributes.isValid(.modifyTime), let kind = Self.timeKind(newAttributes.modifyTime) {
            set.valid |= SetAttr.mtime
            set.mtimeKind = kind
            set.mtime = newAttributes.modifyTime
            consumed.insert(.modifyTime)
        }
        if newAttributes.isValid(.birthTime) {
            set.valid |= SetAttr.crtime
            set.crtime = newAttributes.birthTime
            consumed.insert(.birthTime)
        }
        if newAttributes.isValid(.flags) {
            set.valid |= SetAttr.flags
            set.flags = newAttributes.flags
            consumed.insert(.flags)
        }
        let applied = consumed
        let done: Reply<Attr> = { result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let attr):
                newAttributes.consumedAttributes = applied
                it.update(attr)
                replyHandler(FSSetAttributesResult(attributes: it.attributes(), freeSpace: nil), nil)
            }
        }
        if set.valid == 0 {
            transport.getattr(ino: it.ino, fh: 0, who, reply: done)
        } else {
            transport.setattr(ino: it.ino, fh: 0, set, who, reply: done)
        }
    }

    private static func timeKind(_ t: timespec) -> TimeKind? {
        if t.tv_nsec == Int(UTIME_OMIT) { return nil }
        return t.tv_nsec == Int(UTIME_NOW) ? .now : .given
    }

    func readSymbolicLink(_ item: FSItem, context: FSContext, replyHandler: @escaping (FSReadSymlinkResult?, (any Error)?) -> Void) {
        guard let it = resolve(item) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        transport.readlink(ino: it.ino, Caller(context)) { result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let target):
                replyHandler(FSReadSymlinkResult(contents: FSFileName(data: Data(target)), symlinkAttributes: it.attributes()), nil)
            }
        }
    }

    func enumerateDirectory(_ directory: FSItem, startingAt cookie: FSDirectoryCookie, verifier: FSDirectoryVerifier, attributes: FSItem.GetAttributesRequest?, packer: FSDirectoryEntryPacker, context: FSContext, replyHandler: @escaping (FSEnumerateDirectoryResult?, (any Error)?) -> Void) {
        guard let dir = resolve(directory) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        // a plain number before the 27.3 sdk, a type of its own since
        let raw = unsafeBitCast(verifier, to: UInt64.self)
        let cursor = raw == Mapping.noListingVerifier ? 0 : raw
        DirectoryEnumeration(
            transport: transport, dir: dir, cookie: cookie.rawValue, cursor: cursor, wanted: attributes,
            packer: packer, who: Caller(context), reply: replyHandler
        ).start()
    }

    // writes are granted write-through so proj sees each one as it happens
    private static func coherency(for mode: FSVolume.DataCacheMode, directory: Bool) -> FSVolume.KernelCacheCoherencyType {
        switch mode {
        case .none: return .noCache
        case .readWithCache: return .readCache
        case .readWriteWithCache: return directory ? .readCache : .writeThrough
        @unknown default: return .noCache
        }
    }

    func open(_ item: FSItem, modes: FSVolume.OpenModes, cacheMode: FSVolume.DataCacheMode, context: FSContext, replyHandler: @escaping (FSOpenItemResult?, (any Error)?) -> Void) {
        guard let it = resolve(item) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        let granted = Self.coherency(for: cacheMode, directory: it.isDirectory)
        guard !it.isDirectory, !modes.isEmpty else {
            it.cacheState = (cacheMode, granted)
            return replyHandler(FSOpenItemResult(grantedCoherency: granted), nil)
        }
        acquireFile(it, write: modes.contains(.write), Caller(context)) { [self] result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let file):
                finish(it, file)
                it.cacheState = (cacheMode, granted)
                replyHandler(FSOpenItemResult(grantedCoherency: granted), nil)
            }
        }
    }

    func upgrade(_ item: FSItem, cacheMode: FSVolume.DataCacheMode, context: FSContext, replyHandler: @escaping (FSUpgradeItemResult?, (any Error)?) -> Void) {
        guard let it = resolve(item) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        let granted = Self.coherency(for: cacheMode, directory: it.isDirectory)
        it.cacheState = (cacheMode, granted)
        replyHandler(FSUpgradeItemResult(grantedCoherency: granted), nil)
    }

    // the last close of an item, once the kernel has let go of its cached data
    func close(_ item: FSItem, context: FSContext, replyHandler: @escaping () -> Void) {
        guard let it = resolve(item) else { return replyHandler() }
        it.cacheState = (.none, .noCache)
        guard let file = it.detachFile() else { return replyHandler() }
        transport.flush(ino: it.ino, fh: file.fh, Caller(context)) { [self] _ in
            finish(it, file)
            replyHandler()
        }
    }

    // drops what the kernel caches for each item proj names; one fskit holds no item for has nothing cached
    private func apply(_ note: Notification) {
        let errno: Int32
        switch note {
        case .invalidateItem(_, let ino):
            errno = invalidate(items.item(ino))
        case .invalidateEntry(_, let parent, _):
            errno = invalidate(items.item(parent))
        case .delete(_, let parent, let child, _):
            let dirErr = invalidate(items.item(parent))
            let childErr = invalidate(items.item(child))
            errno = dirErr != 0 ? dirErr : childErr
        case .unknown:
            errno = ENOSYS
        }
        transport.notified(seq: note.seq, errno: errno)
    }

    // an invalidation keeps the granted state and clears attributes, data and, for a directory, its names
    private func invalidate(_ item: ProjItem?) -> Int32 {
        guard let item else { return 0 }
        let (mode, coherency) = item.cacheState
        guard let error = setCacheState(for: item, cacheMode: mode, coherencyType: coherency, action: .pushInvalidate) else { return 0 }
        let ns = error as NSError
        return ns.domain == NSPOSIXErrorDomain ? Int32(truncatingIfNeeded: ns.code) : EIO
    }

    func read(from item: FSItem, at offset: off_t, length: Int, into buffer: FSMutableFileDataBuffer, replyHandler: @escaping (FSReadFileResult?, (any Error)?) -> Void) {
        guard let it = resolve(item) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        let want = min(length, Int(buffer.length))
        guard want > 0, offset >= 0 else {
            return replyHandler(FSReadFileResult(bytesRead: 0, itemAttributes: it.attributes(request: FSReadFileResult.requestedAttributes)), nil)
        }
        acquireFile(it, write: false, .current) { [self] result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let file):
                ReadJob(
                    transport: transport, item: it, file: file, buffer: buffer, start: UInt64(offset), want: want,
                    release: { [self] in finish(it, file) }, reply: replyHandler
                ).next()
            }
        }
    }

    func write(contents: Data, to item: FSItem, at offset: off_t, replyHandler: @escaping (FSWriteFileResult?, (any Error)?) -> Void) {
        guard let it = resolve(item) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        guard !contents.isEmpty, offset >= 0 else {
            return replyHandler(FSWriteFileResult(bytesWritten: 0, itemAttributes: it.attributes(), freeSpace: nil), nil)
        }
        acquireFile(it, write: true, .current) { [self] result in
            switch result {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let file):
                WriteJob(
                    transport: transport, item: it, file: file, contents: contents, start: UInt64(offset),
                    release: { [self] in finish(it, file) }, reply: replyHandler
                ).next()
            }
        }
    }

    func preallocateSpace(for item: FSItem, at offset: off_t, length: Int, flags: FSVolume.PreallocateFlags, context: FSContext, replyHandler: @escaping (FSPreallocateResult?, (any Error)?) -> Void) {
        guard let it = resolve(item) else { return replyHandler(nil, fs_errorForPOSIXError(EINVAL)) }
        let who = Caller(context)
        let fromEnd = flags.contains(.fromEOF)
        acquireFile(it, write: true, who) { [self] opened in
            switch opened {
            case .failure(let failure):
                replyHandler(nil, Mapping.error(failure))
            case .success(let file):
                let conclude: (POSIXFailure?) -> Void = { [self] failure in
                    finish(it, file)
                    if let failure {
                        replyHandler(nil, Mapping.error(failure))
                    } else {
                        replyHandler(FSPreallocateResult(bytesAllocated: length, itemAttributes: it.attributes(), freeSpace: nil), nil)
                    }
                }
                transport.getattr(ino: it.ino, fh: file.fh, who) { [self] current in
                    switch current {
                    case .failure(let failure):
                        conclude(failure)
                    case .success(let attr):
                        it.update(attr)
                        let start = fromEnd ? attr.size : UInt64(max(offset, 0))
                        // keep-size mode: preallocation must not change the file length
                        transport.fallocate(ino: it.ino, fh: file.fh, offset: start, length: UInt64(truncatingIfNeeded: length), mode: 1, who) { [self] done in
                            if done.failure == nil {
                                transport.getattr(ino: it.ino, fh: file.fh, who) { refreshed in
                                    if case .success(let a) = refreshed { it.update(a) }
                                    conclude(nil)
                                }
                            } else {
                                conclude(done.failure)
                            }
                        }
                    }
                }
            }
        }
    }

    func listXattrs(of item: FSItem, context: FSContext, replyHandler: @escaping (FSListXattrsResult?, (any Error)?) -> Void) {
        replyHandler(FSListXattrsResult(xattrNames: []), nil)
    }

    func getXattr(named name: FSFileName, of item: FSItem, context: FSContext, replyHandler: @escaping (FSGetXattrResult?, (any Error)?) -> Void) {
        replyHandler(nil, fs_errorForPOSIXError(ENOATTR))
    }

    func setXattr(named name: FSFileName, to value: Data?, on item: FSItem, policy: FSVolume.SetXattrPolicy, context: FSContext, replyHandler: @escaping (FSSetXattrResult?, (any Error)?) -> Void) {
        // enotsup sends the kernel to its ._ fallback, which createItem refuses with eperm: refusing here saves those trips
        replyHandler(nil, fs_errorForPOSIXError(policy == .delete ? ENOATTR : EPERM))
    }
}
