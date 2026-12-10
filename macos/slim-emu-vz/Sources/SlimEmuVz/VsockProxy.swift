import Darwin
import Foundation
import Virtualization

/// Bridges Unix domain socket connections from Rust `slim-vmm` to `VZVirtioSocketDevice` ports.
///
/// Wire handshake per connection (matches `crates/slim-vmm/src/vz.rs`):
/// 1. Client writes 4-byte big-endian `UInt32` guest vsock port.
/// 2. Server writes `0x00` on success, or `0x01` + 2-byte big-endian length + UTF-8 error string.
/// 3. On success, raw bytes are pumped bidirectionally until EOF or `disconnectAll()`.
final class VsockProxy {
    private struct ActiveBridge {
        let connection: VZVirtioSocketConnection
        let clientFd: Int32
    }

    private let socketPath: String
    private let vmRunner: VmRunner
    private let acceptQueue = DispatchQueue(label: "dev.slimemu.vz.vsock.accept")
    private let pumpQueue = DispatchQueue(label: "dev.slimemu.vz.vsock.pump", attributes: .concurrent)

    private let lock = NSLock()
    private var serverFd: Int32 = -1
    private var stopped = false
    private var nextBridgeId: UInt64 = 1
    private var activeBridges: [UInt64: ActiveBridge] = [:]

    init(socketPath: String, vmRunner: VmRunner) {
        self.socketPath = socketPath
        self.vmRunner = vmRunner
    }

    func start() throws {
        let fd = try createUnixListeningSocket(path: socketPath)
        lock.lock()
        serverFd = fd
        stopped = false
        lock.unlock()

        acceptQueue.async { [weak self] in
            self?.acceptLoop(listenFd: fd)
        }
    }

    func stop() {
        lock.lock()
        stopped = true
        let fd = serverFd
        serverFd = -1
        lock.unlock()

        if fd >= 0 {
            Darwin.close(fd)
        }
        disconnectAll()
        unlink(socketPath)
    }

    func activeConnectionCount() -> Int {
        lock.lock()
        defer { lock.unlock() }
        return activeBridges.count
    }

    /// Close and release every active `VZVirtioSocketConnection` before VM pause/snapshot/stop.
    func disconnectAll() {
        lock.lock()
        let bridges = activeBridges
        activeBridges.removeAll()
        lock.unlock()

        for (_, bridge) in bridges {
            Darwin.shutdown(bridge.clientFd, SHUT_RDWR)
            Darwin.close(bridge.clientFd)
            bridge.connection.close()
        }
    }

    private func acceptLoop(listenFd: Int32) {
        while true {
            var addr = sockaddr()
            var len = socklen_t(MemoryLayout<sockaddr>.size)
            let clientFd = Darwin.accept(listenFd, &addr, &len)
            if clientFd < 0 {
                if errno == EINTR {
                    continue
                }
                lock.lock()
                let isStopped = stopped
                lock.unlock()
                if isStopped {
                    break
                }
                continue
            }

            // Prevent SIGPIPE when peer disconnects abruptly.
            var one: Int32 = 1
            setsockopt(clientFd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))

            pumpQueue.async { [weak self] in
                self?.handleClient(clientFd: clientFd)
            }
        }
    }

    private func handleClient(clientFd: Int32) {
        var portBytes = [UInt8](repeating: 0, count: 4)
        guard readExact(fd: clientFd, buffer: &portBytes, count: 4) else {
            Darwin.close(clientFd)
            return
        }

        let port =
            (UInt32(portBytes[0]) << 24)
            | (UInt32(portBytes[1]) << 16)
            | (UInt32(portBytes[2]) << 8)
            | UInt32(portBytes[3])

        let sem = DispatchSemaphore(value: 0)
        var connectResult: Result<VZVirtioSocketConnection, Error>!
        vmRunner.connectVsock(port: port) { result in
            connectResult = result
            sem.signal()
        }
        sem.wait()

        switch connectResult! {
        case .failure(let err):
            sendProxyError(fd: clientFd, message: err.localizedDescription)
            Darwin.close(clientFd)

        case .success(let connection):
            let okByte: [UInt8] = [vsockProxyOk]
            guard writeAll(fd: clientFd, buffer: okByte, count: 1) else {
                connection.close()
                Darwin.close(clientFd)
                return
            }

            let bridgeId: UInt64
            lock.lock()
            bridgeId = nextBridgeId
            nextBridgeId += 1
            activeBridges[bridgeId] = ActiveBridge(connection: connection, clientFd: clientFd)
            lock.unlock()

            let vsockFd = connection.fileDescriptor
            let group = DispatchGroup()

            group.enter()
            pumpQueue.async {
                copyLoop(from: clientFd, to: vsockFd)
                Darwin.shutdown(vsockFd, SHUT_WR)
                group.leave()
            }

            group.enter()
            pumpQueue.async {
                copyLoop(from: vsockFd, to: clientFd)
                Darwin.shutdown(clientFd, SHUT_WR)
                group.leave()
            }

            group.wait()

            lock.lock()
            let removed = activeBridges.removeValue(forKey: bridgeId)
            lock.unlock()

            if let removed {
                Darwin.close(removed.clientFd)
                removed.connection.close()
            }
        }
    }
}

private func sendProxyError(fd: Int32, message: String) {
    let utf8 = Array(message.utf8.prefix(Int(UInt16.max)))
    let len = UInt16(utf8.count)
    var payload: [UInt8] = [vsockProxyErr, UInt8(len >> 8), UInt8(len & 0xff)]
    payload.append(contentsOf: utf8)
    _ = writeAll(fd: fd, buffer: payload, count: payload.count)
}

private func copyLoop(from srcFd: Int32, to dstFd: Int32) {
    var buf = [UInt8](repeating: 0, count: 64 * 1024)
    while true {
        let n = buf.withUnsafeMutableBytes { ptr in
            Darwin.read(srcFd, ptr.baseAddress, ptr.count)
        }
        if n > 0 {
            if !writeAll(fd: dstFd, buffer: buf, count: n) {
                break
            }
        } else if n == 0 {
            break
        } else if errno == EINTR {
            continue
        } else {
            break
        }
    }
}

func readExact(fd: Int32, buffer: inout [UInt8], count: Int) -> Bool {
    var total = 0
    while total < count {
        let n = buffer.withUnsafeMutableBytes { ptr in
            Darwin.read(fd, ptr.baseAddress!.advanced(by: total), count - total)
        }
        if n > 0 {
            total += n
        } else if n == 0 {
            return false
        } else if errno == EINTR {
            continue
        } else {
            return false
        }
    }
    return true
}

func writeAll(fd: Int32, buffer: [UInt8], count: Int) -> Bool {
    var written = 0
    while written < count {
        let n = buffer.withUnsafeBytes { ptr in
            Darwin.write(fd, ptr.baseAddress!.advanced(by: written), count - written)
        }
        if n > 0 {
            written += n
        } else if n < 0 && errno == EINTR {
            continue
        } else {
            return false
        }
    }
    return true
}

func createUnixListeningSocket(path: String) throws -> Int32 {
    unlink(path)

    let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
    guard fd >= 0 else {
        throw VmRunnerError.operationFailed("socket(AF_UNIX) failed: errno=\(errno)")
    }

    var addr = sockaddr_un()
    addr.sun_family = sa_family_t(AF_UNIX)
    let pathBytes = Array(path.utf8)
    let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
    guard pathBytes.count < maxLen else {
        Darwin.close(fd)
        throw VmRunnerError.invalidConfiguration("Unix socket path too long: \(path)")
    }

    withUnsafeMutableBytes(of: &addr.sun_path) { rawBuf in
        for (i, byte) in pathBytes.enumerated() {
            rawBuf[i] = byte
        }
        rawBuf[pathBytes.count] = 0
    }

    let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
    let bindRc = withUnsafePointer(to: &addr) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
            Darwin.bind(fd, sockPtr, addrLen)
        }
    }
    guard bindRc == 0 else {
        let err = errno
        Darwin.close(fd)
        throw VmRunnerError.operationFailed("bind(\(path)) failed: errno=\(err)")
    }

    guard Darwin.listen(fd, 32) == 0 else {
        let err = errno
        Darwin.close(fd)
        unlink(path)
        throw VmRunnerError.operationFailed("listen(\(path)) failed: errno=\(err)")
    }

    return fd
}
