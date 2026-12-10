// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "slim-emu-vz",
    platforms: [
        .macOS(.v14),
    ],
    products: [
        .executable(name: "slim-emu-vz", targets: ["slim-emu-vz"]),
    ],
    targets: [
        .executableTarget(
            name: "slim-emu-vz",
            path: "Sources/SlimEmuVz"
        ),
    ]
)
