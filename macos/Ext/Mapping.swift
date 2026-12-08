import FSKit
import Foundation

extension Result {
    var failure: Failure? {
        if case .failure(let f) = self { return f }
        return nil
    }
}

enum Mapping {
    static let rootIno: UInt64 = 1
    private static let highBit: UInt64 = 1 << 63

    // the directory verifier standing for "no proj listing"; proj never hands it out as a cursor id (RESERVED_CURSOR in serve.rs)
    static let noListingVerifier: UInt64 = .max

    // like macfuse's noappledouble: the kernel's ._ sidecars never exist here, so its own cleanup never runs
    static func isAppleDouble(_ name: FSFileName) -> Bool {
        isAppleDouble(name.data)
    }

    static func isAppleDouble(_ name: some Sequence<UInt8>) -> Bool {
        name.starts(with: [0x2e, 0x5f])
    }

    // fskit reserves ids 1 (parent of root) and 2 (root); proj ino 1 and 2 are remapped around them
    static func fsID(_ ino: UInt64) -> FSItem.Identifier {
        let raw: UInt64
        switch ino {
        case 1: raw = 2
        case 2: raw = highBit | 2
        default: raw = ino
        }
        return FSItem.Identifier(rawValue: raw) ?? .invalid
    }

    static func itemType(_ kind: UInt8) -> FSItem.ItemType {
        switch kind {
        case 1: return .file
        case 2: return .directory
        case 3: return .symlink
        case 4: return .fifo
        case 5: return .charDevice
        case 6: return .blockDevice
        case 7: return .socket
        default: return .unknown
        }
    }

    static func error(_ failure: POSIXFailure) -> Error {
        fs_errorForPOSIXError(failure.code)
    }

    static func now() -> timespec {
        var ts = timespec()
        clock_gettime(CLOCK_REALTIME, &ts)
        return ts
    }

    // a nil request fills every attribute
    static func attributes(_ attr: Attr, parent: FSItem.Identifier, request: FSItem.GetAttributesRequest? = nil) -> FSItem.Attributes {
        let a = FSItem.Attributes()
        func wanted(_ x: FSItem.Attribute) -> Bool { request?.isAttributeWanted(x) ?? true }
        if wanted(.fileID) { a.fileID = fsID(attr.ino) }
        if wanted(.parentID) { a.parentID = parent }
        if wanted(.type) { a.type = itemType(attr.kind) }
        if wanted(.mode) { a.mode = UInt32(attr.perm) }
        if wanted(.linkCount) { a.linkCount = attr.nlink }
        if wanted(.uid) { a.uid = attr.uid }
        if wanted(.gid) { a.gid = attr.gid }
        if wanted(.size) { a.size = attr.size }
        if wanted(.allocSize) { a.allocSize = attr.blocks &* 512 }
        if wanted(.accessTime) { a.accessTime = attr.atime }
        if wanted(.modifyTime) { a.modifyTime = attr.mtime }
        if wanted(.changeTime) { a.changeTime = attr.ctime }
        if wanted(.birthTime) { a.birthTime = attr.crtime }
        if wanted(.flags) { a.flags = attr.flags }
        return a
    }
}
