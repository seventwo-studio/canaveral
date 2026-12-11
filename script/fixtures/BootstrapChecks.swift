// swift-tools-version: 6.0
import PackageDescription
let package = Package(name: "BootstrapChecks", platforms: [.macOS("26.0")], targets: [
.target(name: "CanaveralGuestPTYSupport"),
.target(name: "CanaveralVMCore", dependencies: ["CanaveralGuestPTYSupport"]),
.target(name: "CanaveralGuestDesktop", dependencies: ["CanaveralVMCore"]),
.target(name: "CanaveralMachines", dependencies: ["CanaveralVMCore"], exclude: ["DesktopModel.swift", "DesktopsView.swift", "Views.swift"]),
.testTarget(name: "BootstrapTests", dependencies: ["CanaveralVMCore", "CanaveralMachines", "CanaveralGuestDesktop"])
])
