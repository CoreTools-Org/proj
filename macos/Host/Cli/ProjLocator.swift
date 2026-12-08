import Foundation

enum ProjLocator {
    static let installCommand = "curl -fsSL https://proj.sh/install.sh | sh"

    static func candidates(environment: [String: String], home: URL, bundle: URL = Bundle.main.bundleURL) -> [URL] {
        var urls: [URL] = []
        if let override = environment["PROJ_BIN"], !override.isEmpty {
            urls.append(URL(fileURLWithPath: override))
        }
        urls.append(bundle.appending(path: "Contents/Helpers/proj"))
        urls.append(home.appending(path: ".local/bin/proj"))
        urls.append(URL(fileURLWithPath: "/opt/homebrew/bin/proj"))
        urls.append(URL(fileURLWithPath: "/usr/local/bin/proj"))
        return urls
    }

    static func locate(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        home: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> URL? {
        candidates(environment: environment, home: home).first {
            FileManager.default.isExecutableFile(atPath: $0.path)
        }
    }
}

enum ChildEnvironment {
    static func make() -> [String: String] {
        var environment = ProcessInfo.processInfo.environment
        let home = FileManager.default.homeDirectoryForCurrentUser
        let preferred = [home.appending(path: ".local/bin").path, "/opt/homebrew/bin", "/usr/local/bin"]
        let fallback = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        let existing = environment["PATH"]?.split(separator: ":").map(String.init) ?? []
        var seen = Set<String>()
        let merged = (preferred + existing + fallback).filter { seen.insert($0).inserted }
        environment["PATH"] = merged.joined(separator: ":")
        environment["NO_COLOR"] = "1"
        return environment
    }
}
