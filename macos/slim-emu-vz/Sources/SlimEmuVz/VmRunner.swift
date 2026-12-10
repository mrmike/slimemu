import Darwin
import Foundation
import Virtualization

enum VmRunnerError: LocalizedError {
    case alreadyStarted
    case notRunning
    case missingSocketDevice
    case invalidConfiguration(String)
    case operationFailed(String)

    var errorDescription: String? {
        switch self {
        case .alreadyStarted:
            return "VM has already been started"
        case .notRunning:
            return "VM is not running"
        case .missingSocketDevice:
            return "virtio-vsock device is not configured on this VM"
        case .invalidConfiguration(let detail):
            return "invalid VM configuration: \(detail)"
        case .operationFailed(let detail):
            return detail
        }
    }
}

/// Manages a single Apple `Virtualization.framework` Linux/Android VM instance.
///
/// All `VZVirtualMachine` methods are invoked on `vmQueue`, while synchronous RPC callers wait
/// outside `vmQueue` via `DispatchSemaphore` so `VZVirtualMachine` completion handlers (which run
/// on `vmQueue`) can never deadlock.
final class VmRunner: NSObject, VZVirtualMachineDelegate {
    private let vmQueue = DispatchQueue(label: "dev.slimemu.vz.vm")
    private var vm: VZVirtualMachine?
    private var serialFileHandle: FileHandle?
    private var netFileHandle: FileHandle?
    private var netGuestSocketPath: String?
    private var networkModeName: String?
    private var machineIdentifier = VZGenericMachineIdentifier()
    private var networkMacAddress: VZMACAddress?
    private var state: VzVmState = .idle
    weak var vsockProxy: VsockProxy?

    deinit {
        cleanupNetworkSocket()
    }

    func currentStatus() -> VzStatus {
        vmQueue.sync {
            VzStatus(
                state: state,
                activeVsockConnections: vsockProxy?.activeConnectionCount() ?? 0,
                pid: UInt32(getpid())
            )
        }
    }

    func start(params: VzStartParams) throws {
        try awaitOnVmQueue { done in
            guard self.vm == nil else {
                done(VmRunnerError.alreadyStarted)
                return
            }
            self.state = .starting
            do {
                self.machineIdentifier = VZGenericMachineIdentifier()
                self.networkMacAddress = params.offline
                    ? nil
                    : VZMACAddress.randomLocallyAdministered()
                let config = try self.buildConfiguration(params: params)
                let machine = VZVirtualMachine(configuration: config, queue: self.vmQueue)
                machine.delegate = self
                self.vm = machine

                machine.start { result in
                    switch result {
                    case .success:
                        self.state = .running
                        done(nil)
                    case .failure(let err):
                        self.state = .error
                        self.vm = nil
                        self.cleanupNetworkSocket()
                        done(err)
                    }
                }
            } catch {
                self.state = .error
                self.cleanupNetworkSocket()
                done(error)
            }
        }
    }

    func stop() throws {
        try awaitOnVmQueue { done in
            guard let machine = self.vm else {
                self.cleanupNetworkSocket()
                self.state = .stopped
                done(nil)
                return
            }

            self.vsockProxy?.disconnectAll()

            let finish: (Error?) -> Void = { err in
                self.state = .stopped
                self.vm = nil
                try? self.serialFileHandle?.close()
                self.serialFileHandle = nil
                self.cleanupNetworkSocket()
                done(err)
            }

            if machine.canStop {
                machine.stop { err in
                    finish(err)
                }
            } else if machine.canRequestStop {
                do {
                    try machine.requestStop()
                    finish(nil)
                } catch {
                    finish(error)
                }
            } else {
                finish(nil)
            }
        }
    }

    func pause() throws {
        try awaitOnVmQueue { done in
            guard let machine = self.vm else {
                done(VmRunnerError.notRunning)
                return
            }
            // Sever open VZVirtioSocketConnection objects before pause (Section 4.1 gotcha).
            self.vsockProxy?.disconnectAll()

            machine.pause { result in
                switch result {
                case .success:
                    self.state = .paused
                    done(nil)
                case .failure(let err):
                    done(err)
                }
            }
        }
    }

    func resume() throws {
        try awaitOnVmQueue { done in
            guard let machine = self.vm else {
                done(VmRunnerError.notRunning)
                return
            }
            machine.resume { result in
                switch result {
                case .success:
                    self.state = .running
                    done(nil)
                case .failure(let err):
                    done(err)
                }
            }
        }
    }

    func saveSnapshot(outDir: String) throws {
        try awaitOnVmQueue { done in
            guard let machine = self.vm else {
                done(VmRunnerError.notRunning)
                return
            }

            // Drop all open vsock connections cleanly before pausing & saving machine state.
            self.vsockProxy?.disconnectAll()

            let dirUrl = URL(fileURLWithPath: outDir, isDirectory: true)
            do {
                try FileManager.default.createDirectory(at: dirUrl, withIntermediateDirectories: true)
            } catch {
                done(error)
                return
            }
            let stateUrl = dirUrl.appendingPathComponent("machine-state.vzsave")
            let machineIdUrl = dirUrl.appendingPathComponent("machine-id.bin")
            let macUrl = dirUrl.appendingPathComponent("network-mac.txt")
            let modeUrl = dirUrl.appendingPathComponent("network-mode.txt")
            // `saveMachineStateTo` fails if the destination file already exists (e.g. checkpoint overwrite).
            if FileManager.default.fileExists(atPath: stateUrl.path) {
                try? FileManager.default.removeItem(at: stateUrl)
            }
            do {
                try self.machineIdentifier.dataRepresentation.write(to: machineIdUrl, options: .atomic)
                if let mac = self.networkMacAddress {
                    try mac.string.write(to: macUrl, atomically: true, encoding: .utf8)
                } else if FileManager.default.fileExists(atPath: macUrl.path) {
                    try? FileManager.default.removeItem(at: macUrl)
                }
                if let modeName = self.networkModeName {
                    try modeName.write(to: modeUrl, atomically: true, encoding: .utf8)
                } else if FileManager.default.fileExists(atPath: modeUrl.path) {
                    try? FileManager.default.removeItem(at: modeUrl)
                }
            } catch {
                done(error)
                return
            }
            let wasRunning = (self.state == .running)

            let saveAndResume: () -> Void = {
                machine.saveMachineStateTo(url: stateUrl) { saveErr in
                    if let saveErr {
                        done(saveErr)
                        return
                    }
                    if wasRunning {
                        machine.resume { resumeResult in
                            switch resumeResult {
                            case .success:
                                self.state = .running
                                done(nil)
                            case .failure(let err):
                                done(err)
                            }
                        }
                    } else {
                        done(nil)
                    }
                }
            }

            if wasRunning {
                machine.pause { pauseResult in
                    switch pauseResult {
                    case .success:
                        self.state = .paused
                        saveAndResume()
                    case .failure(let err):
                        done(err)
                    }
                }
            } else {
                saveAndResume()
            }
        }
    }

    func restoreSnapshot(params: VzStartParams, snapDir: String) throws {
        try awaitOnVmQueue { done in
            guard self.vm == nil else {
                done(VmRunnerError.alreadyStarted)
                return
            }

            self.state = .starting
            do {
                let snapUrl = URL(fileURLWithPath: snapDir, isDirectory: true)
                let machineIdUrl = snapUrl.appendingPathComponent("machine-id.bin")
                if let idData = try? Data(contentsOf: machineIdUrl),
                   let restoredId = VZGenericMachineIdentifier(dataRepresentation: idData)
                {
                    self.machineIdentifier = restoredId
                } else {
                    self.machineIdentifier = VZGenericMachineIdentifier()
                }

                if !params.offline {
                    let modeUrl = snapUrl.appendingPathComponent("network-mode.txt")
                    let savedMode = ((try? String(contentsOf: modeUrl, encoding: .utf8)) ?? "nat")
                        .trimmingCharacters(in: .whitespacesAndNewlines)
                    let requestedMode = (params.netSocket?.isEmpty == false) ? "usernet" : "nat"
                    if !savedMode.isEmpty && savedMode != requestedMode {
                        throw VmRunnerError.invalidConfiguration(
                            "snapshot network mode mismatch: saved=\(savedMode), requested=\(requestedMode)"
                        )
                    }
                }

                let macUrl = snapUrl.appendingPathComponent("network-mac.txt")
                if !params.offline,
                   let macStr = try? String(contentsOf: macUrl, encoding: .utf8)
                       .trimmingCharacters(in: .whitespacesAndNewlines),
                   let restoredMac = VZMACAddress(string: macStr)
                {
                    self.networkMacAddress = restoredMac
                } else {
                    self.networkMacAddress = params.offline
                        ? nil
                        : VZMACAddress.randomLocallyAdministered()
                }

                let config = try self.buildConfiguration(params: params)
                let machine = VZVirtualMachine(configuration: config, queue: self.vmQueue)
                machine.delegate = self
                self.vm = machine

                let stateUrl = snapUrl.appendingPathComponent("machine-state.vzsave")

                machine.restoreMachineStateFrom(url: stateUrl) { restoreErr in
                    if let restoreErr {
                        self.state = .error
                        self.vm = nil
                        self.cleanupNetworkSocket()
                        done(restoreErr)
                        return
                    }
                    machine.resume { resumeResult in
                        switch resumeResult {
                        case .success:
                            self.state = .running
                            done(nil)
                        case .failure(let err):
                            self.state = .error
                            self.vm = nil
                            self.cleanupNetworkSocket()
                            done(err)
                        }
                    }
                }
            } catch {
                self.state = .error
                self.cleanupNetworkSocket()
                done(error)
            }
        }
    }

    /// Connect to a guest `virtio-vsock` port via `VZVirtioSocketDevice.connect(toPort:)`.
    func connectVsock(
        port: UInt32,
        completion: @escaping (Result<VZVirtioSocketConnection, Error>) -> Void
    ) {
        vmQueue.async {
            guard let machine = self.vm, self.state == .running else {
                completion(.failure(VmRunnerError.notRunning))
                return
            }
            guard let socketDevice = machine.socketDevices.first as? VZVirtioSocketDevice else {
                completion(.failure(VmRunnerError.missingSocketDevice))
                return
            }
            socketDevice.connect(toPort: port) { result in
                completion(result)
            }
        }
    }

    // MARK: - VZVirtualMachineDelegate

    func guestDidStop(_ virtualMachine: VZVirtualMachine) {
        state = .stopped
        vsockProxy?.disconnectAll()
        cleanupNetworkSocket()
        fputs("[slim-emu-vz] guest stopped cleanly\n", stderr)
    }

    func virtualMachine(_ virtualMachine: VZVirtualMachine, didStopWithError error: Error) {
        state = .error
        vsockProxy?.disconnectAll()
        cleanupNetworkSocket()
        fputs("[slim-emu-vz] VM stopped with error: \(error.localizedDescription)\n", stderr)
    }

    // MARK: - Configuration Builder

    private func buildConfiguration(params: VzStartParams) throws -> VZVirtualMachineConfiguration {
        let config = VZVirtualMachineConfiguration()

        // Explicit generic platform with persisted machineIdentifier so `restoreMachineStateFrom`
        // matches the saved machine state identically.
        let platform = VZGenericPlatformConfiguration()
        platform.machineIdentifier = self.machineIdentifier
        config.platform = platform

        // Direct Linux kernel + initramfs boot (Section 4.1 — no UEFI/bootloader delay).
        let kernelUrl = URL(fileURLWithPath: params.kernel)
        let bootLoader = VZLinuxBootLoader(kernelURL: kernelUrl)
        bootLoader.commandLine = params.cmdline
        if let initramfs = params.initramfs, !initramfs.isEmpty {
            bootLoader.initialRamdiskURL = URL(fileURLWithPath: initramfs)
        }
        config.bootLoader = bootLoader

        // CPU & RAM.
        let minCpu = VZVirtualMachineConfiguration.minimumAllowedCPUCount
        let maxCpu = VZVirtualMachineConfiguration.maximumAllowedCPUCount
        config.cpuCount = max(minCpu, min(Int(params.cpus), maxCpu))

        let requestedBytes = UInt64(params.ramMb) * 1024 * 1024
        let minMem = VZVirtualMachineConfiguration.minimumAllowedMemorySize
        let maxMem = VZVirtualMachineConfiguration.maximumAllowedMemorySize
        config.memorySize = max(minMem, min(requestedBytes, maxMem))

        // VirtIO Block devices: RO super.img, RW CoW userdata.img, optional RW metadata.img.
        var storageDevices: [VZStorageDeviceConfiguration] = []
        for disk in params.disks {
            let diskUrl = URL(fileURLWithPath: disk.path)
            let attachment = try VZDiskImageStorageDeviceAttachment(
                url: diskUrl,
                readOnly: disk.readOnly
            )
            storageDevices.append(VZVirtioBlockDeviceConfiguration(attachment: attachment))
        }
        config.storageDevices = storageDevices

        // VirtIO-vsock (isolated per-VM namespace on macOS — zero CID collisions).
        config.socketDevices = [VZVirtioSocketDeviceConfiguration()]

        // VirtIO-GPU 2D headless scanout.
        let graphics = VZVirtioGraphicsDeviceConfiguration()
        graphics.scanouts = [
            VZVirtioGraphicsScanoutConfiguration(
                widthInPixels: Int(params.display.width),
                heightInPixels: Int(params.display.height)
            )
        ]
        config.graphicsDevices = [graphics]

        // Per-VM isolated userspace NAT over Unix SOCK_DGRAM when `net_socket` is supplied;
        // falls back to shared Apple VZNATNetworkDeviceAttachment if omitted, or omitted in `--offline`.
        if !params.offline {
            let net = VZVirtioNetworkDeviceConfiguration()
            if let mac = self.networkMacAddress {
                net.macAddress = mac
            } else {
                let mac = VZMACAddress.randomLocallyAdministered()
                self.networkMacAddress = mac
                net.macAddress = mac
            }
            if let hostNetSock = params.netSocket, !hostNetSock.isEmpty {
                net.attachment = try createUserNetAttachment(hostSocketPath: hostNetSock)
                self.networkModeName = "usernet"
            } else {
                net.attachment = VZNATNetworkDeviceAttachment()
                self.networkModeName = "nat"
            }
            config.networkDevices = [net]
        } else {
            self.networkModeName = nil
        }

        // VirtIO-console serial log to host file.
        let serialUrl = URL(fileURLWithPath: params.serialLog)
        let serialDir = serialUrl.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: serialDir, withIntermediateDirectories: true)
        if !FileManager.default.fileExists(atPath: serialUrl.path) {
            FileManager.default.createFile(atPath: serialUrl.path, contents: nil)
        }
        let logHandle = try FileHandle(forWritingTo: serialUrl)
        try logHandle.truncate(atOffset: 0)
        self.serialFileHandle = logHandle

        let serialPort = VZVirtioConsoleDeviceSerialPortConfiguration()
        serialPort.attachment = VZFileHandleSerialPortAttachment(
            fileHandleForReading: nil,
            fileHandleForWriting: logHandle
        )
        config.serialPorts = [serialPort]

        // Entropy device for fast Linux kernel/Android crypto boot.
        config.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]

        // Optional memory balloon for idle reclamation.
        if params.enableBalloon {
            config.memoryBalloonDevices = [VZVirtioTraditionalMemoryBalloonDeviceConfiguration()]
        }

        try config.validate()
        return config
    }

    // MARK: - Userspace NAT Datagram Socket Attachment

    private func createUserNetAttachment(hostSocketPath: String) throws -> VZFileHandleNetworkDeviceAttachment {
        cleanupNetworkSocket()

        let guestPath: String
        if hostSocketPath.hasSuffix("h.sock") {
            guestPath = String(hostSocketPath.dropLast("h.sock".count)) + "g.sock"
        } else {
            guestPath = hostSocketPath + ".g"
        }

        var guestAddr = try makeUnixSockaddr(path: guestPath)
        var hostAddr = try makeUnixSockaddr(path: hostSocketPath)

        unlink(guestPath)
        let fd = Darwin.socket(AF_UNIX, SOCK_DGRAM, 0)
        guard fd >= 0 else {
            throw VmRunnerError.operationFailed("socket(AF_UNIX, SOCK_DGRAM) failed: errno=\(errno)")
        }

        var one: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))

        for size in [Int32(1_048_576), Int32(262_144), Int32(65_536)] {
            var sz = size
            if setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &sz, socklen_t(MemoryLayout<Int32>.size)) == 0 {
                break
            }
        }
        for size in [Int32(4_194_304), Int32(1_048_576), Int32(262_144)] {
            var sz = size
            if setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &sz, socklen_t(MemoryLayout<Int32>.size)) == 0 {
                break
            }
        }

        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
        let bindRc = withUnsafePointer(to: &guestAddr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.bind(fd, sockPtr, addrLen)
            }
        }
        guard bindRc == 0 else {
            let err = errno
            Darwin.close(fd)
            throw VmRunnerError.operationFailed("bind(\(guestPath)) failed: errno=\(err)")
        }

        let connRc = withUnsafePointer(to: &hostAddr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(fd, sockPtr, addrLen)
            }
        }
        guard connRc == 0 else {
            let err = errno
            Darwin.close(fd)
            unlink(guestPath)
            throw VmRunnerError.operationFailed("connect(\(hostSocketPath)) failed: errno=\(err)")
        }

        let hello: [UInt8] = Array("SLIM".utf8)
        let sent = hello.withUnsafeBytes { rawBuf in
            Darwin.send(fd, rawBuf.baseAddress, rawBuf.count, 0)
        }
        guard sent == hello.count else {
            let err = errno
            Darwin.close(fd)
            unlink(guestPath)
            throw VmRunnerError.operationFailed("usernet handshake send failed: errno=\(err)")
        }

        let fh = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        self.netFileHandle = fh
        self.netGuestSocketPath = guestPath

        let attachment = VZFileHandleNetworkDeviceAttachment(fileHandle: fh)
        attachment.maximumTransmissionUnit = 1500
        return attachment
    }

    private func makeUnixSockaddr(path: String) throws -> sockaddr_un {
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = Array(path.utf8)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        guard pathBytes.count < maxLen else {
            throw VmRunnerError.invalidConfiguration("Unix socket path too long: \(path)")
        }
        withUnsafeMutableBytes(of: &addr.sun_path) { rawBuf in
            for (i, byte) in pathBytes.enumerated() {
                rawBuf[i] = byte
            }
            rawBuf[pathBytes.count] = 0
        }
        return addr
    }

    private func cleanupNetworkSocket() {
        try? self.netFileHandle?.close()
        self.netFileHandle = nil
        if let guestPath = self.netGuestSocketPath {
            unlink(guestPath)
            self.netGuestSocketPath = nil
        }
    }

    // MARK: - Queue Helpers

    /// Dispatches an async operation onto `vmQueue` and blocks the *caller* thread until `done` is
    /// invoked, ensuring `vmQueue` remains free to execute `VZVirtualMachine` completion handlers.
    private func awaitOnVmQueue(_ body: @escaping (@escaping (Error?) -> Void) -> Void) throws {
        let sem = DispatchSemaphore(value: 0)
        var capturedError: Error?
        vmQueue.async {
            body { err in
                capturedError = err
                sem.signal()
            }
        }
        sem.wait()
        if let err = capturedError {
            throw err
        }
    }
}
