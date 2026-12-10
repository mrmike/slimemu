import Darwin
import Foundation

/// Newline-delimited JSON-RPC Unix socket server controlled by Rust `slim-vmm`.
final class ControlServer {
    private let socketPath: String
    private let vmRunner: VmRunner
    private let onShutdown: () -> Void
    private let queue = DispatchQueue(label: "dev.slimemu.vz.control")
    private var serverFd: Int32 = -1
    private var stopped = false

    init(socketPath: String, vmRunner: VmRunner, onShutdown: @escaping () -> Void) {
        self.socketPath = socketPath
        self.vmRunner = vmRunner
        self.onShutdown = onShutdown
    }

    func start() throws {
        let fd = try createUnixListeningSocket(path: socketPath)
        serverFd = fd
        stopped = false

        queue.async { [weak self] in
            self?.acceptLoop(listenFd: fd)
        }
    }

    func stop() {
        stopped = true
        if serverFd >= 0 {
            Darwin.close(serverFd)
            serverFd = -1
        }
        unlink(socketPath)
    }

    private func acceptLoop(listenFd: Int32) {
        while !stopped {
            var addr = sockaddr()
            var len = socklen_t(MemoryLayout<sockaddr>.size)
            let clientFd = Darwin.accept(listenFd, &addr, &len)
            if clientFd < 0 {
                if errno == EINTR {
                    continue
                }
                if stopped {
                    break
                }
                continue
            }

            var one: Int32 = 1
            setsockopt(clientFd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))

            handleConnection(clientFd: clientFd)
            Darwin.close(clientFd)
        }
    }

    private func handleConnection(clientFd: Int32) {
        guard let lineData = readLineData(fd: clientFd) else {
            return
        }

        let response = dispatchRequest(data: lineData)
        do {
            var encoded = try JSONEncoder().encode(response)
            encoded.append(UInt8(ascii: "\n"))
            let bytes = Array(encoded)
            _ = writeAll(fd: clientFd, buffer: bytes, count: bytes.count)
        } catch {
            let fallback = Array("{\"status\":\"error\",\"message\":\"encode failed\"}\n".utf8)
            _ = writeAll(fd: clientFd, buffer: fallback, count: fallback.count)
        }
    }

    private func dispatchRequest(data: Data) -> VzResponse {
        let req: VzRequestEnvelope
        do {
            req = try JSONDecoder().decode(VzRequestEnvelope.self, from: data)
        } catch {
            return .error("invalid JSON-RPC request: \(error.localizedDescription)")
        }

        do {
            switch req.method {
            case "start":
                guard let params = req.params else {
                    return .error("missing 'params' for start")
                }
                try vmRunner.start(params: params)
                return .ok(status: vmRunner.currentStatus())

            case "stop":
                try vmRunner.stop()
                return .ok(status: vmRunner.currentStatus())

            case "pause":
                try vmRunner.pause()
                return .ok(status: vmRunner.currentStatus())

            case "resume":
                try vmRunner.resume()
                return .ok(status: vmRunner.currentStatus())

            case "save_snapshot":
                guard let outDir = req.outDir else {
                    return .error("missing 'out_dir' for save_snapshot")
                }
                try vmRunner.saveSnapshot(outDir: outDir)
                return .ok(status: vmRunner.currentStatus())

            case "restore_snapshot":
                guard let params = req.params, let snapDir = req.snapDir else {
                    return .error("missing 'params' or 'snap_dir' for restore_snapshot")
                }
                try vmRunner.restoreSnapshot(params: params, snapDir: snapDir)
                return .ok(status: vmRunner.currentStatus())

            case "status":
                return .ok(status: vmRunner.currentStatus())

            case "shutdown":
                try? vmRunner.stop()
                DispatchQueue.global().asyncAfter(deadline: .now() + 0.05) { [onShutdown] in
                    onShutdown()
                }
                return .ok(status: vmRunner.currentStatus())

            default:
                return .error("unknown method '\(req.method)'")
            }
        } catch {
            return .error(error.localizedDescription)
        }
    }
}

private func readLineData(fd: Int32) -> Data? {
    var data = Data()
    var byte: UInt8 = 0
    while true {
        let n = Darwin.read(fd, &byte, 1)
        if n == 1 {
            if byte == UInt8(ascii: "\n") {
                break
            }
            data.append(byte)
            if data.count > 1024 * 1024 {
                return nil
            }
        } else if n == 0 {
            break
        } else if errno == EINTR {
            continue
        } else {
            return nil
        }
    }
    return data.isEmpty ? nil : data
}
