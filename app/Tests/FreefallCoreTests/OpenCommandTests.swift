import Foundation
import Testing
@testable import FreefallCore

/// `open "name"`: the line instant commands send for "open Safari" and
/// "open the Downloads folder" (src/freefall/instant.py).
@Suite struct OpenCommandTests {
    @Test func parses() throws {
        #expect(CommandParser.parse("open \"Safari\"")?.command == .open(target: "Safari"))
        #expect(CommandParser.parse("open \"~/Projects\"")?.command == .open(target: "~/Projects"))
        #expect(CommandParser.parse("open \"\"")?.command == nil)
        let long = "http://localhost:3000/d/abc?from=now-6h&q=" + String(repeating: "x", count: 3000)
        #expect(CommandParser.parse("open \"\(long)\"")?.command == .open(target: long))
        #expect(CommandParser.parse("Open the app and click Send") == nil)  // prose
        let c = Command.open(target: "Safari")
        #expect(c.verb == "open" && c.isMutating && c.point == nil)
        var held = HeldState()
        #expect(try EventPlanner.plan(c, mapping: nil, held: &held).isEmpty)  // no input events
    }

    let home = "/Homes/me"
    let folders: Set<String> = ["/Homes/me", "/Homes/me/Downloads", "/Homes/me/Desktop", "/Homes/me/Projects", "/Applications"]
    let apps: [String: [String]] = [
        "/Applications": ["Safari.app", "Visual Studio Code.app", "Notes.txt"],
        "/System/Applications": ["System Settings.app", "Notes.app"],
        "/System/Applications/Utilities": ["Terminal.app"],
    ]

    let files: Set<String> = ["/Homes/me/report.pdf", "/Applications/Safari.app", "/Homes/me/-n.txt"]

    func resolve(_ name: String) -> OpenTarget? {
        OpenTarget.resolve(name, home: home, isFolder: { folders.contains($0) }, exists: { files.contains($0) }, list: { apps[$0] ?? [] })
    }

    @Test func resolvesFoldersAndApps() {
        #expect(resolve("downloads") == .folder(path: "/Homes/me/Downloads"))
        #expect(resolve("Desktop") == .folder(path: "/Homes/me/Desktop"))
        #expect(resolve("home") == .folder(path: "/Homes/me"))
        #expect(resolve("applications") == .folder(path: "/Applications"))
        #expect(resolve("~/Projects") == .folder(path: "/Homes/me/Projects"))
        #expect(resolve("~") == .folder(path: "/Homes/me"))
        #expect(resolve("safari") == .app(path: "/Applications/Safari.app"))
        #expect(resolve("visual studio code") == .app(path: "/Applications/Visual Studio Code.app"))
        #expect(resolve("System Settings") == .app(path: "/System/Applications/System Settings.app"))
        #expect(resolve("terminal.app") == .app(path: "/System/Applications/Utilities/Terminal.app"))
        #expect(resolve("Notes") == .app(path: "/System/Applications/Notes.app"))  // never Notes.txt
    }

    @Test func resolvesPathsToFilesAndApps() {
        #expect(resolve("~/report.pdf") == .link(url: URL(fileURLWithPath: "/Homes/me/report.pdf"), browser: nil))
        #expect(resolve("~/-n.txt") == .link(url: URL(fileURLWithPath: "/Homes/me/-n.txt"), browser: nil))
        #expect(resolve("/Applications/Safari.app") == .app(path: "/Applications/Safari.app"))
    }

    @Test func readsAnyLink() {
        for link in ["https://example.com/a?b=c#d", "file:///tmp/a.txt", "x-apple.systempreferences:com.apple.preference"] {
            #expect(OpenTarget.linkURL(link)?.absoluteString == link)
        }
        #expect(OpenTarget.linkURL("https://example.com/a b")?.absoluteString == "https://example.com/a%20b")
        for name in ["Safari", "Halo: Reach", "/tmp/a:b", "~/a:b", ""] { #expect(OpenTarget.linkURL(name) == nil, "\(name)") }
    }

    @Test func missingThingsAreNotFound() {
        #expect(resolve("Nonexistent") == nil)
        #expect(resolve("") == nil)
        #expect(resolve("~/Projects/../../../etc") == nil)  // standardized, not a known folder
        #expect(resolve("/etc/passwd") == nil)
        #expect(resolve("~/Downloads/../Desktop") == .folder(path: "/Homes/me/Desktop"))
        #expect(resolve("Utilities/Terminal") == nil)  // app names have no slash
        #expect(resolve("~someone") == nil)
    }
}
