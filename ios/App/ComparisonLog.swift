import Foundation

enum ComparisonLog {
    struct Delivered: Sendable {
        let job: UInt64
        let time: Date
        let seconds: Double
        let source: Engine.Source
        let ms: Int
        let text: String
    }

    private static let queue = DispatchQueue(label: "computer.see.comparison-log", qos: .utility)
    private static let file = FileManager.default
        .urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        .appendingPathComponent("compare.jsonl")

    static func write(_ winner: Delivered, other: Engine.Comparison) {
        queue.async {
            let record: [String: Any] = [
                "time": Int64(winner.time.timeIntervalSince1970 * 1000),
                "audio_s": winner.seconds,
                "winner": winner.source.rawValue,
                "winner_ms": winner.ms, "loser_ms": other.ms,
                "winner_text": winner.text, "loser_text": other.text,
            ]
            guard let line = try? JSONSerialization.data(withJSONObject: record, options: [.sortedKeys]) else { return }
            var file = Self.file
            let previous = (try? Data(contentsOf: file)) ?? Data()
            var data = Data()
            for oldLine in previous.split(separator: 0x0A).suffix(499) {
                data.append(contentsOf: oldLine)
                data.append(0x0A)
            }
            data.append(line)
            data.append(0x0A)
            do {
                try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
                try data.write(to: file, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
                var resourceValues = URLResourceValues()
                resourceValues.isExcludedFromBackup = true
                try file.setResourceValues(resourceValues)
            } catch {
                Diagnostics.log("compare_log_write_failed")
            }
        }
    }

    static func erase() {
        queue.async {
            do {
                try FileManager.default.removeItem(at: file)
            } catch CocoaError.fileNoSuchFile {
            } catch {
                Diagnostics.log("compare_log_erase_failed")
            }
        }
    }
}
