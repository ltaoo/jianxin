import Foundation
import Darwin

@main
struct DesktopLogTests {
    static func printer(_ text: String, log: FileHandle?) throws -> Process {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/printf")
        process.arguments = ["%s", text]
        captureDesktopOutput(process, log: log)
        try process.run()
        return process
    }

    static func wait(_ processes: [Process]) {
        let deadline = Date().addingTimeInterval(5)
        while processes.contains(where: { $0.isRunning }) && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.01)
        }
        for process in processes {
            if process.isRunning { process.terminate() }
            assert(!process.isRunning, "logging must drain without blocking the child")
            assert(process.terminationStatus == 0)
        }
    }

    static func main() throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let url = directory.appendingPathComponent("desktop.log")
        let first = openDesktopLog(url)!
        let second = openDesktopLog(url)!
        let count = 65536
        wait(try [printer(String(repeating: "A", count: count), log: first),
                  printer(String(repeating: "B", count: count), log: second)])
        let deadline = Date().addingTimeInterval(5)
        while (try Data(contentsOf: url).count) < count * 2 && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.01)
        }
        let data = try Data(contentsOf: url)
        assert(data.count == count * 2, "independent log handles must append without overwriting")
        assert(data.filter { $0 == 65 }.count == count)
        assert(data.filter { $0 == 66 }.count == count)

        let closed = try FileHandle(forWritingTo: url)
        try closed.close()
        // More than a pipe buffer proves failed or unavailable logs are still drained.
        wait(try [printer(String(repeating: "X", count: count), log: closed),
                  printer(String(repeating: "Y", count: count), log: nil)])
        assert(openDesktopLog(directory) == nil)
        try fullLog(directory.appendingPathComponent("full.log"), count: count)
        print("Desktop logging tests passed: concurrent append, failed writes, unavailable log, full log")
    }

    static func fullLog(_ url: URL, count: Int) throws {
        let log = openDesktopLog(url)!
        var original = rlimit()
        assert(getrlimit(RLIMIT_FSIZE, &original) == 0)
        let previous = signal(SIGXFSZ, SIG_IGN)
        var full = original
        full.rlim_cur = 0
        assert(setrlimit(RLIMIT_FSIZE, &full) == 0)
        defer {
            assert(setrlimit(RLIMIT_FSIZE, &original) == 0)
            signal(SIGXFSZ, previous)
        }
        wait(try [printer(String(repeating: "Z", count: count), log: log)])
        let data = try Data(contentsOf: url)
        assert(data.isEmpty, "failed log writes must not terminate the child")
    }
}
