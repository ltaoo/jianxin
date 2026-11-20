import Foundation
import Darwin

func openDesktopLog(_ url: URL) -> FileHandle? {
    try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
    let descriptor = open(url.path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0o600)
    guard descriptor >= 0 else { return nil }
    return FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
}

func captureDesktopOutput(_ process: Process, log: FileHandle?) {
    // Keep draining even when the disk is full: Rust's print macros panic on write errors.
    let output = Pipe()
    output.fileHandleForReading.readabilityHandler = { reader in
        let data = reader.availableData
        if data.isEmpty {
            reader.readabilityHandler = nil
            return
        }
        try? log?.write(contentsOf: data)
    }
    process.standardOutput = output
    process.standardError = output
}
