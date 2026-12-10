import Darwin
import Foundation

struct CliOptions {
    let controlSocket: String
    let vsockSocket: String
}

func parseArgs(_ args: [String]) -> CliOptions? {
    var controlSocket: String?
    var vsockSocket: String?

    var i = 1
    while i < args.count {
        switch args[i] {
        case "--control-socket":
            guard i + 1 < args.count else { return nil }
            controlSocket = args[i + 1]
            i += 2
        case "--vsock-socket":
            guard i + 1 < args.count else { return nil }
            vsockSocket = args[i + 1]
            i += 2
        case "-h", "--help":
            fputs("Usage: slim-emu-vz --control-socket <path> --vsock-socket <path>\n", stderr)
            exit(0)
        default:
            fputs("Unknown argument: \(args[i])\n", stderr)
            return nil
        }
    }

    guard let ctrl = controlSocket, let vsock = vsockSocket else {
        return nil
    }
    return CliOptions(controlSocket: ctrl, vsockSocket: vsock)
}

guard let opts = parseArgs(CommandLine.arguments) else {
    fputs("Usage: slim-emu-vz --control-socket <path> --vsock-socket <path>\n", stderr)
    exit(2)
}

let runner = VmRunner()
let vsockProxy = VsockProxy(socketPath: opts.vsockSocket, vmRunner: runner)
runner.vsockProxy = vsockProxy

var controlServer: ControlServer!

let shutdownAll: () -> Void = {
    try? runner.stop()
    vsockProxy.stop()
    controlServer?.stop()
    exit(0)
}

controlServer = ControlServer(
    socketPath: opts.controlSocket,
    vmRunner: runner,
    onShutdown: shutdownAll
)

// Handle SIGINT and SIGTERM gracefully so Unix sockets & VMs are cleaned up.
signal(SIGINT, SIG_IGN)
signal(SIGTERM, SIG_IGN)

let sigIntSource = DispatchSource.makeSignalSource(signal: SIGINT, queue: .main)
sigIntSource.setEventHandler(handler: shutdownAll)
sigIntSource.resume()

let sigTermSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .main)
sigTermSource.setEventHandler(handler: shutdownAll)
sigTermSource.resume()

do {
    try vsockProxy.start()
    try controlServer.start()
} catch {
    fputs("[slim-emu-vz] startup failed: \(error.localizedDescription)\n", stderr)
    vsockProxy.stop()
    controlServer.stop()
    exit(1)
}

dispatchMain()
