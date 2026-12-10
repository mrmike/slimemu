import Foundation

/// Wire status byte for successful vsock proxy handshake (matches `slim_proto::VSOCK_PROXY_OK`).
let vsockProxyOk: UInt8 = 0x00

/// Wire status byte for failed vsock proxy handshake (matches `slim_proto::VSOCK_PROXY_ERR`).
let vsockProxyErr: UInt8 = 0x01

struct VzDiskConfig: Codable {
    let path: String
    let readOnly: Bool

    enum CodingKeys: String, CodingKey {
        case path
        case readOnly = "read_only"
    }
}

struct VzDisplayConfig: Codable {
    let width: UInt32
    let height: UInt32
    let dpi: UInt32
}

struct VzStartParams: Codable {
    let id: String
    let kernel: String
    let initramfs: String?
    let cmdline: String
    let ramMb: UInt32
    let cpus: UInt32
    let display: VzDisplayConfig
    let disks: [VzDiskConfig]
    let offline: Bool
    let serialLog: String
    let enableBalloon: Bool
    let netSocket: String?

    enum CodingKeys: String, CodingKey {
        case id
        case kernel
        case initramfs
        case cmdline
        case ramMb = "ram_mb"
        case cpus
        case display
        case disks
        case offline
        case serialLog = "serial_log"
        case enableBalloon = "enable_balloon"
        case netSocket = "net_socket"
    }
}

/// Incoming JSON-RPC request from Rust `slim-vmm` (`crates/slim-proto/src/vz.rs`).
struct VzRequestEnvelope: Decodable {
    let method: String
    let params: VzStartParams?
    let outDir: String?
    let snapDir: String?

    enum CodingKeys: String, CodingKey {
        case method
        case params
        case outDir = "out_dir"
        case snapDir = "snap_dir"
    }
}

enum VzVmState: String, Codable {
    case idle
    case starting
    case running
    case paused
    case stopped
    case error
}

struct VzStatus: Codable {
    let state: VzVmState
    let activeVsockConnections: Int
    let pid: UInt32

    enum CodingKeys: String, CodingKey {
        case state
        case activeVsockConnections = "active_vsock_connections"
        case pid
    }
}

struct VzResponse: Encodable {
    let status: String
    let vmStatus: VzStatus?
    let message: String?

    enum CodingKeys: String, CodingKey {
        case status
        case vmStatus = "vm_status"
        case message
    }

    static func ok(status: VzStatus? = nil) -> VzResponse {
        VzResponse(status: "ok", vmStatus: status, message: nil)
    }

    static func error(_ message: String) -> VzResponse {
        VzResponse(status: "error", vmStatus: nil, message: message)
    }
}
