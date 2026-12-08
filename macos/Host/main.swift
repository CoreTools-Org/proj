import Foundation

// the CLI reads this exit contract: 0 enabled, 1 disabled, 2 missing, 3 query failed; a `--status` launch never shows UI
if CommandLine.arguments.dropFirst().contains("--status") {
    let (queried, failure) = ModuleProbe.currentStatus()
    guard let status = queried else {
        FileHandle.standardError.write(Data("proj: cannot query file system extensions: \(failure ?? "unknown error")\n".utf8))
        exit(3)
    }
    print(status.label)
    exit(status.rawValue)
}

ProjApp.main()
