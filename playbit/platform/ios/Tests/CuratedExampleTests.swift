import Foundation

@main enum CuratedExampleTests {
    static func entry(_ id: String = "example") -> [String: Any] {
        ["id": id, "name": "Example", "description": "Everyone with the example can read and edit these tasks.",
         "invitation": "https://playbit.app/s#11111111111111111111A1",
         "source": "https://github.com/playbit/playbit/tree/main/guests/shared-note"]
    }
    static func reject(_ value: Any?) {
        do { _ = try CuratedExample.parse(value); preconditionFailure("accepted invalid examples") }
        catch { precondition(error.localizedDescription.contains("saved session")) }
    }
    static func main() throws {
        let empty = try CuratedExample.parse([])
        precondition(empty.isEmpty)
        let examples = try CuratedExample.parse([entry()])
        precondition(examples[0].name == "Example")
        precondition(examples[0].description.contains("read and edit"))
        precondition(examples[0].source.absoluteString == entry()["source"] as? String)
        reject(nil); reject([entry(), entry()])
        reject((0..<5).map { entry("example-\($0)") })
        for (field, value) in [("name", ""), ("description", String(repeating: "é", count: 257)),
                               ("invitation", "https://other.invalid/s#11111111111111111111A1"),
                               ("invitation", "https://playbit.app/s#0000000000000000000000"),
                               ("source", "file:///private/profile"), ("source", "https://user:password@example.com/")] {
            var bad = entry(); bad[field] = value; reject([bad])
        }
        let benchmark = CommandLine.arguments.contains("--benchmark")
        if benchmark {
            let input = (0..<4).map { entry("example-\($0)") }
            var times: [UInt64] = []
            for _ in 0..<1000 {
                let start = DispatchTime.now().uptimeNanoseconds
                let value = try CuratedExample.parse(input)
                precondition(value.count == 4)
                times.append(DispatchTime.now().uptimeNanoseconds - start)
            }
            times.sort()
            print("4 bundled examples, parse p99: \(times[989]) ns; excludes UIKit and remote open")
        }
        print("Curated example validation passed")
    }
}
