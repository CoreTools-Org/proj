import ExtensionFoundation
import FSKit
import Foundation

@main
struct ProjExtension: UnaryFileSystemExtension {
    let fileSystem = ProjFileSystem()
}

// hands a non-sendable value to a queue that is known to use it from one place at a time
struct Unchecked<T>: @unchecked Sendable {
    let value: T
}

final class ProjFileSystem: FSUnaryFileSystem, FSUnaryFileSystemOperations, @unchecked Sendable {
    private let lock = NSLock()
    private var volume: ProjVolume?

    func probeResource(resource: FSResource, replyHandler: @escaping (FSProbeResult?, (any Error)?) -> Void) {
        replyHandler(.usable(name: "proj", containerID: FSContainerIdentifier(uuid: UUID())), nil)
    }

    func loadResource(resource: FSResource, options: FSTaskOptions, replyHandler: @escaping (FSVolume?, (any Error)?) -> Void) {
        guard let generic = resource as? FSGenericURLResource else {
            replyHandler(nil, fs_errorForPOSIXError(EINVAL))
            return
        }
        let target: Handshake.Target
        do {
            target = try Handshake.parse(generic.url)
        } catch {
            replyHandler(nil, fs_errorForPOSIXError((error as? POSIXFailure)?.code ?? EINVAL))
            return
        }
        let reply = Unchecked(value: replyHandler)
        // the handshake waits on the peer, so it runs off the filesystem queue
        DispatchQueue.global().async { [self] in
            let transport: Transport
            do {
                transport = Transport(fd: try Handshake.connect(service: target.service))
            } catch {
                reply.value(nil, fs_errorForPOSIXError((error as? POSIXFailure)?.code ?? EIO))
                return
            }
            transport.start()
            transport.initialize { [self] result in
                switch result {
                case .failure(let failure):
                    transport.hangup()
                    reply.value(nil, Mapping.error(failure))
                case .success(let maxWrite):
                    transport.setMaxWrite(maxWrite)
                    let loaded = ProjVolume(transport: transport, name: target.volumeName)
                    let previous = lock.withLock {
                        let old = volume
                        volume = loaded
                        return old
                    }
                    previous?.shutdown()
                    containerStatus = .ready
                    reply.value(loaded, nil)
                }
            }
        }
    }

    func unloadResource(resource: FSResource, options: FSTaskOptions, replyHandler: @escaping ((any Error)?) -> Void) {
        let current = lock.withLock {
            let old = volume
            volume = nil
            return old
        }
        current?.shutdown()
        replyHandler(nil)
    }
}
