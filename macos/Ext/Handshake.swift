import Darwin
import Foundation

// obtains the connected socket from the proj process: mach hello, reply carrying a fileport, fileport -> fd
enum Handshake {
    static let servicePrefix = "H2X57PJPJ6.app.coretools.proj.m"
    static let timeoutMs: UInt32 = 10_000

    struct Target {
        let service: String
        let volumeName: String
    }

    static func parse(_ url: URL) throws -> Target {
        guard
            url.scheme == "proj", url.host == "mach",
            let parts = URLComponents(url: url, resolvingAgainstBaseURL: false),
            parts.path.hasPrefix("/")
        else { throw POSIXFailure(code: EINVAL) }
        let service = String(parts.path.dropFirst())
        guard service.hasPrefix(servicePrefix), service.utf8.count < 128, !service.contains("/") else {
            throw POSIXFailure(code: EINVAL)
        }
        let name = parts.queryItems?.first { $0.name == "v" }?.value ?? ""
        return Target(service: service, volumeName: name.isEmpty ? "proj" : name)
    }

    // blocks for up to the timeout; never call it from a filesystem queue
    static func connect(service: String) throws -> Int32 {
        var send: mach_port_t = 0
        guard proj_lookup_service(service, &send) == KERN_SUCCESS else { throw POSIXFailure(code: ENOENT) }
        defer { proj_release_send_right(send) }

        var filePort: mach_port_t = 0
        let kr = proj_hello_exchange(send, timeoutMs, &filePort)
        guard kr == KERN_SUCCESS else {
            let timedOut = kr == MACH_RCV_TIMED_OUT || kr == MACH_SEND_TIMED_OUT
            throw POSIXFailure(code: timedOut ? ETIMEDOUT : EIO)
        }
        defer { proj_release_send_right(filePort) }

        let fd = fileport_makefd(filePort)
        guard fd >= 0 else { throw POSIXFailure(code: errno) }
        return fd
    }
}
