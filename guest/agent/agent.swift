// CoreFerry guest agent, built as libferry.dylib and run by FerryProbe.app (loader.c), which holds
// the Screen Recording permission.
//
// It captures each of an app's windows (its main window, menus, pop-overs) with ScreenCaptureKit,
// each alone (its display without every other window, cropped to it: see streamFilter), and names
// each finished frame's IOSurface on stdout. The host
// reads that surface's pixels straight from reims-vgpu by its id, so no pixels cross here.
//
//   open FerryProbe.app --args --stream <App Name> [--commands <fifo>]
//       one line per frame of each window:   frame <window id> <surface id> <width> <height>
//       and from the FIFO, one command per line:  raise <window id> | close <window id>
//                                                 | menu <path> | press <path>
//       the app's menu bar's titles, whenever they change:  menubar <JSON array of titles>
//       a menu's items, as asked:                           menu <path> <JSON array of items>
//       the app's real windows (Accessibility's: not pop-overs, sheets or menus), when they
//       change:                                             windows <JSON array of window ids>
//       where a path is the menu bar item's index, then each item's index, joined by dots.
//   open FerryProbe.app --args <App Name> [seconds]
//       the probe: prints each frame's surface, then a summary.
import AppKit
import ApplicationServices
import CoreMedia
import CoreVideo
import Foundation
import IOSurface
import ScreenCaptureKit

/// Writes one line to stdout; each window's stream calls it on its own queue.
let sayLock = NSLock()
func say(_ s: String) {
    sayLock.lock()
    fputs(s + "\n", stdout)
    fflush(stdout)
    sayLock.unlock()
}

/// The IOSurface of a complete frame, or nil for idle, blank and other frames that carry no new
/// pixels.
func completeSurface(_ sb: CMSampleBuffer) -> IOSurfaceRef? {
    guard let pb = sb.imageBuffer,
          let infos = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false)
              as? [[SCStreamFrameInfo: Any]],
          let raw = infos.first?[.status] as? Int,
          SCFrameStatus(rawValue: raw) == .complete else { return nil }
    return CVPixelBufferGetIOSurface(pb)?.takeUnretainedValue()
}

/// The window an app's user sees as its own: its frontmost normal-layer window of a real size.
func mainWindow(of app: String, in content: SCShareableContent) -> SCWindow? {
    content.windows.first {
        $0.owningApplication?.applicationName == app && $0.windowLayer == 0
            && $0.frame.width > 40 && $0.frame.height > 40 && $0.isOnScreen
    }
}

/// The guest display's pixels per point.
func backingScale() -> CGFloat {
    NSScreen.main?.backingScaleFactor ?? 1
}

/// Logs how long a new window's stream takes to its first frame (FERRY_TIMING=1 in the agent's
/// environment, or a file ~/CoreFerry/timing).
let timing = ProcessInfo.processInfo.environment["FERRY_TIMING"] != nil
    || FileManager.default.fileExists(atPath: NSHomeDirectory() + "/CoreFerry/timing")

/// How many named frames the agent holds (Streamer.held); the stream's queue must be deeper.
let heldFrames = 3

func configuration(for w: SCWindow) -> SCStreamConfiguration {
    let scale = backingScale()
    let cfg = SCStreamConfiguration()
    cfg.width = max(1, Int((w.frame.width * scale).rounded()))
    cfg.height = max(1, Int((w.frame.height * scale).rounded()))
    cfg.pixelFormat = kCVPixelFormatType_32BGRA
    cfg.minimumFrameInterval = CMTime(value: 1, timescale: 120)
    cfg.showsCursor = false
    cfg.ignoreShadowsSingleWindow = true
    // A window's own shadow falls under its rounded corners; the Linux compositor draws its own.
    cfg.ignoreShadowsDisplay = true
    // Room for the frames the agent holds while the host reads them, and the ones being drawn.
    cfg.queueDepth = heldFrames + 3
    return cfg
}

// MARK: - Streaming

/// The windows the stream of `w` leaves out: every other window over its frame (other apps', the
/// app's own, the desktop's). Those elsewhere on the display are outside its crop, so a menu
/// that opens away from `w` does not change its filter.
func overlapping(_ w: SCWindow, in content: SCShareableContent) -> [SCWindow] {
    content.windows.filter { $0.windowID != w.windowID && $0.frame.intersects(w.frame) }
}

/// The capture filter for window `w`: its display without the windows over it, so the stream
/// shows `w` alone, with what lies outside its shape transparent. macOS replaces the traffic
/// lights of a window captured by a filter that names it or its app (desktopIndependentWindow,
/// display including) with a "being shared" capsule; one that only excludes the others leaves
/// them. (Excluding every app but excepting `w` fills the rest black, corners included.)
func streamFilter(for w: SCWindow, content: SCShareableContent) -> (SCContentFilter, SCDisplay)? {
    let center = CGPoint(x: w.frame.midX, y: w.frame.midY)
    guard let display = content.displays.first(where: { $0.frame.contains(center) })
        ?? content.displays.first(where: { $0.frame.intersects(w.frame) }) ?? content.displays.first else {
        return nil
    }
    return (SCContentFilter(display: display, excludingWindows: overlapping(w, in: content)), display)
}

func configuration(for w: SCWindow, on display: SCDisplay) -> SCStreamConfiguration {
    let cfg = configuration(for: w)
    cfg.sourceRect = CGRect(x: w.frame.minX - display.frame.minX, y: w.frame.minY - display.frame.minY,
                            width: w.frame.width, height: w.frame.height)
    return cfg
}

/// The guest's menu bar height in points.
let menuBarHeight: CGFloat = 30

/// Where `frame` (a window's, in global top-left points) must move to lie whole on `display`
/// below the menu bar, or nil where it does already. A window larger than the display keeps its
/// top-left on it.
func onScreenOrigin(of frame: CGRect, on display: SCDisplay) -> CGPoint? {
    let d = display.frame
    let top = d.minY + menuBarHeight
    let x = max(d.minX, min(frame.minX, d.maxX - frame.width))
    let y = max(top, min(frame.minY, d.maxY - frame.height))
    return (x, y) == (frame.minX, frame.minY) ? nil : CGPoint(x: x, y: y)
}

/// The window server's id of an Accessibility window (private, but what every window manager
/// for macOS uses).
@_silgen_name("_AXUIElementGetWindow")
func _AXUIElementGetWindow(_ element: AXUIElement, _ id: UnsafeMutablePointer<CGWindowID>) -> AXError

/// The Accessibility element of app `pid`'s window `id`, else its window whose frame is `frame`,
/// where the agent may see it (the Accessibility permission).
func axWindow(pid: pid_t, frame: CGRect, id: CGWindowID? = nil) -> AXUIElement? {
    let app = AXUIElementCreateApplication(pid)
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &value) == .success,
          let windows = value as? [AXUIElement] else { return nil }
    if let id {
        for win in windows {
            var wid: CGWindowID = 0
            if _AXUIElementGetWindow(win, &wid) == .success, wid == id { return win }
        }
    }
    for win in windows {
        var p: CFTypeRef?, sz: CFTypeRef?
        var pos = CGPoint.zero, size = CGSize.zero
        guard AXUIElementCopyAttributeValue(win, kAXPositionAttribute as CFString, &p) == .success,
              AXUIElementCopyAttributeValue(win, kAXSizeAttribute as CFString, &sz) == .success,
              AXValueGetValue(p as! AXValue, .cgPoint, &pos),
              AXValueGetValue(sz as! AXValue, .cgSize, &size) else { continue }
        if abs(pos.x - frame.minX) < 2, abs(pos.y - frame.minY) < 2,
           abs(size.width - frame.width) < 2, abs(size.height - frame.height) < 2 {
            return win
        }
    }
    return nil
}

/// Moves the window of app `pid` whose frame is `frame` to `origin` with the Accessibility API.
/// False where the agent may not (no Accessibility permission) or no window matched.
@discardableResult
func moveWindow(pid: pid_t, frame: CGRect, to origin: CGPoint) -> Bool {
    guard let win = axWindow(pid: pid, frame: frame) else { return false }
    var to = origin
    guard let v = AXValueCreate(.cgPoint, &to) else { return false }
    return AXUIElementSetAttributeValue(win, kAXPositionAttribute as CFString, v) == .success
}

// MARK: - Menus

/// The app the agent streams, for its menu bar.
var streamedApp = ""

func appPid() -> pid_t? {
    NSWorkspace.shared.runningApplications.first { $0.localizedName == streamedApp }?.processIdentifier
}

func ax(_ e: AXUIElement, _ attr: String) -> CFTypeRef? {
    var v: CFTypeRef?
    return AXUIElementCopyAttributeValue(e, attr as CFString, &v) == .success ? v : nil
}

func axChildren(_ e: AXUIElement) -> [AXUIElement] {
    (ax(e, kAXChildrenAttribute) as? [AXUIElement]) ?? []
}

/// The app's menu bar items.
func menuBarItems() -> [AXUIElement] {
    guard let pid = appPid(), let bar = ax(AXUIElementCreateApplication(pid), kAXMenuBarAttribute) else { return [] }
    return axChildren(bar as! AXUIElement)
}

/// The menu item (or menu bar item) at `path`.
func menuElement(_ path: [Int]) -> AXUIElement? {
    let bar = menuBarItems()
    guard let first = path.first, first < bar.count else { return nil }
    var e = bar[first]
    for i in path.dropFirst() {
        guard let menu = axChildren(e).first else { return nil }
        let items = axChildren(menu)
        guard i < items.count else { return nil }
        e = items[i]
    }
    return e
}

/// The items of the menu under the menu (bar) item at `path`. With `open`, a menu of the menu bar
/// is opened in the guest first and cancelled after: macOS brings a menu's items up to date
/// (enabled, checked, the items of menus such as History) only as it opens.
func menuItems(_ path: [Int], open: Bool = false) -> [[String: Any]] {
    guard let e = menuElement(path), let menu = axChildren(e).first else { return [] }
    var opened = false
    if open && path.count == 1 {
        AXUIElementSetMessagingTimeout(e, 0.5)
        opened = AXUIElementPerformAction(e, kAXPressAction as CFString) == .success
    }
    defer {
        if opened { AXUIElementPerformAction(menu, kAXCancelAction as CFString) }
    }
    var items: [[String: Any]] = axChildren(menu).map { item in
        let title = ax(item, kAXTitleAttribute) as? String ?? ""
        let enabled = ax(item, kAXEnabledAttribute) as? Bool ?? false
        var d: [String: Any] = ["t": title, "e": enabled]
        if title.isEmpty && !enabled { d["sep"] = true }
        if let k = ax(item, kAXMenuItemCmdCharAttribute) as? String, !k.isEmpty {
            d["k"] = k
            d["m"] = ax(item, kAXMenuItemCmdModifiersAttribute) as? Int ?? 0
        } else if let g = ax(item, kAXMenuItemCmdGlyphAttribute) as? Int, g != 0 {
            d["g"] = g
            d["m"] = ax(item, kAXMenuItemCmdModifiersAttribute) as? Int ?? 0
        }
        if let mark = ax(item, kAXMenuItemMarkCharAttribute) as? String, !mark.isEmpty { d["x"] = true }
        // An alternate (shown in place of the item before it while a modifier is held) names its
        // primary item.
        if let sub = axChildren(item).first, (ax(sub, kAXRoleAttribute) as? String) == kAXMenuRole { d["s"] = true }
        return d
    }
    // Alternates (an item macOS shows in place of the one before it while a modifier is held):
    // Accessibility does not say which items they are. One has the key of the item just before
    // it, with its title, or with only Option added.
    for n in items.indices.dropFirst() {
        let (a, b) = (items[n - 1], items[n])
        guard let k = b["k"] as? String, k == a["k"] as? String,
              let ma = a["m"] as? Int, let mb = b["m"] as? Int, ma != mb else { continue }
        if (b["t"] as? String) == (a["t"] as? String) || mb == ma | 2 { items[n]["alt"] = true }
    }
    return items
}

func json(_ v: Any) -> String {
    guard let data = try? JSONSerialization.data(withJSONObject: v) else { return "[]" }
    return String(decoding: data, as: UTF8.self)
}

/// The menu bar's titles as last told the host.
var lastMenuBar = ""

/// Tells the host the menu bar's titles where they changed (or always, with `force`).
func reportMenuBar(force: Bool = false) {
    let titles = menuBarItems().map { ax($0, kAXTitleAttribute) as? String ?? "" }
    let line = json(titles)
    if force || line != lastMenuBar, !titles.isEmpty {
        lastMenuBar = line
        say("menubar \(line)")
    }
}

func parsePath(_ s: Substring) -> [Int]? {
    let p = s.split(separator: ".").compactMap { Int($0) }
    return p.isEmpty ? nil : p
}

/// Carries out a command from the host (`raise <id>`, `close <id>`) on the app's window `id`:
/// raise makes it the app's key window and the app the active one, as a click on it would; close
/// presses its close button.
func command(_ line: String) async {
    let f = line.split(separator: " ")
    switch (f.first, f.count) {
    case ("menus", 1):
        reportMenuBar(force: true)
        return
    case ("menu", 2), ("menu!", 2):
        if let p = parsePath(f[1]) {
            let t = Date()
            let items = menuItems(p, open: f[0] == "menu!")
            if timing { fputs("\(f[0]) \(f[1]): \(Int(-t.timeIntervalSinceNow * 1000)) ms\n", stderr) }
            say("menu \(f[1]) \(json(items))")
        }
        return
    case ("attrs", 2):
        if let p = parsePath(f[1]), let e = menuElement(p) {
            var names: CFArray?
            AXUIElementCopyAttributeNames(e, &names)
            let list = (names as? [String] ?? []).map { "\($0)=\(ax(e, $0).map { "\($0)".replacingOccurrences(of: "\n", with: " ") }?.prefix(50) ?? "nil")" }
            say("attrs \(f[1]) \(list.joined(separator: " | "))")
        }
        return
    case ("axwindows", 1):
        if let pid = appPid() {
            let app = AXUIElementCreateApplication(pid)
            let list = ((ax(app, kAXWindowsAttribute) as? [AXUIElement]) ?? []).map { w -> String in
                var id: CGWindowID = 0
                _ = _AXUIElementGetWindow(w, &id)
                return "\(id):\(ax(w, kAXRoleAttribute) as? String ?? "?")/\(ax(w, kAXSubroleAttribute) as? String ?? "?")"
            }
            say("axwindows \(list.joined(separator: " "))")
        }
        return
    case ("press", 2):
        if let p = parsePath(f[1]), let e = menuElement(p) {
            NSRunningApplication(processIdentifier: appPid() ?? 0)?.activate()
            AXUIElementPerformAction(e, kAXPressAction as CFString)
        }
        return
    default:
        break
    }
    guard f.count == 2, let id = CGWindowID(f[1]),
          let content = try? await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false),
          let w = content.windows.first(where: { $0.windowID == id }),
          let pid = w.owningApplication?.processID else {
        fputs("command \(line): no such window\n", stderr)
        return
    }
    guard let win = axWindow(pid: pid, frame: w.frame, id: id) else {
        fputs("command \(line): no Accessibility element for it (trusted: \(AXIsProcessTrusted()))\n", stderr)
        return
    }
    switch f[0] {
    case "raise":
        AXUIElementSetAttributeValue(win, kAXMinimizedAttribute as CFString, kCFBooleanFalse)
        AXUIElementSetAttributeValue(win, kAXMainAttribute as CFString, kCFBooleanTrue)
        AXUIElementPerformAction(win, kAXRaiseAction as CFString)
        NSRunningApplication(processIdentifier: pid)?.activate()
    case "close":
        var button: CFTypeRef?
        if AXUIElementCopyAttributeValue(win, kAXCloseButtonAttribute as CFString, &button) == .success,
           let button {
            AXUIElementPerformAction(button as! AXUIElement, kAXPressAction as CFString)
        }
    default:
        fputs("command \(line): unknown\n", stderr)
    }
}

/// The windows of an app worth a stream: its on-screen windows of a real size, menus and pop-overs
/// (higher layers) included.
func captured(of app: String, in content: SCShareableContent) -> [SCWindow] {
    content.windows.filter {
        $0.owningApplication?.applicationName == app && $0.isOnScreen && $0.windowLayer >= 0
            && $0.frame.width > 4 && $0.frame.height > 4
    }
}

/// One window's stream.
final class WindowStream: NSObject, SCStreamOutput, SCStreamDelegate {
    let id: CGWindowID
    var stream: SCStream?
    /// What the running stream captures: the window's frame, its display and the windows left out.
    var frame: CGRect = .null
    var display: CGDirectDisplayID = 0
    var excluded = Set<CGWindowID>()
    let queue: DispatchQueue
    /// The last frames named, held on the frames' queue: ScreenCaptureKit draws the next frame into
    /// a surface as soon as its sample buffer is let go of, so holding these keeps each named
    /// surface untouched while the host reads it (`heldFrames` frames on).
    var held: [CMSampleBuffer] = []
    var failed = false

    init(id: CGWindowID) {
        self.id = id
        queue = DispatchQueue(label: "frames-\(id)")
    }

    /// When the stream was asked for, for the timing of its first frame (FERRY_TIMING).
    var asked = Date()
    var first = true

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, let surf = completeSurface(sb) else { return }
        if first {
            first = false
            if timing { fputs("window \(id): first frame \(Int(-asked.timeIntervalSinceNow * 1000)) ms after its stream was asked\n", stderr) }
        }
        held.append(sb)
        if held.count > heldFrames { held.removeFirst() }
        say("frame \(id) \(IOSurfaceGetID(surf)) \(IOSurfaceGetWidth(surf)) \(IOSurfaceGetHeight(surf))")
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        fputs("stream of window \(id) stopped: \(error)\n", stderr)
        failed = true
    }

    /// Starts the stream, or brings its filter and crop up to date with `w`.
    func update(_ w: SCWindow, content: SCShareableContent) async {
        guard let (filter, d) = streamFilter(for: w, content: content) else { return }
        let others = Set(overlapping(w, in: content).map(\.windowID))
        guard let s = stream else {
            asked = Date()
            let s = SCStream(filter: filter, configuration: configuration(for: w, on: d), delegate: self)
            do {
                try s.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
                try await s.startCapture()
                stream = s
                (frame, display, excluded) = (w.frame, d.displayID, others)
            } catch {
                fputs("capture of window \(id) refused: \(error)\n", stderr)
                failed = true
            }
            return
        }
        if d.displayID != display || others != excluded {
            (display, excluded) = (d.displayID, others)
            try? await s.updateContentFilter(filter)
        }
        if w.frame != frame {
            frame = w.frame
            try? await s.updateConfiguration(configuration(for: w, on: d))
        }
    }

    func stop() async {
        if let s = stream {
            stream = nil
            try? await s.stopCapture()
        }
    }
}

/// Streams every window of an app, each on its own, and keeps its windows whole on the display.
final class Capturer {
    let app: String
    var streams: [CGWindowID: WindowStream] = [:]
    /// Each normal window's frame at the last tick, and how many ticks it has stayed: a window
    /// past the display's edge is moved back once it is still, not while a drag moves it.
    var still: [CGWindowID: (CGRect, Int)] = [:]
    var warnedAX = false

    init(app: String) { self.app = app }

    func tick() async {
        let t0 = Date()
        guard let content = try? await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true) else {
            return
        }
        let listed = -t0.timeIntervalSinceNow
        let wins = captured(of: app, in: content)
        for (id, ws) in streams where ws.failed || !wins.contains(where: { $0.windowID == id }) {
            streams[id] = nil
            await ws.stop()
        }
        for w in wins {
            let ws = streams[w.windowID] ?? WindowStream(id: w.windowID)
            if timing && streams[w.windowID] == nil {
                fputs("window \(w.windowID): seen, the window list took \(Int(listed * 1000)) ms\n", stderr)
            }
            streams[w.windowID] = ws
            await ws.update(w, content: content)
        }
        keepOnScreen(content)
        reportWindows()
    }

    /// The app's windows Accessibility lists, as last told the host.
    var lastWindows = ""

    /// Tells the host which of the app's windows are real ones where that changed. The window
    /// server lists a pop-over (Safari's Downloads) as a window like any other; Accessibility
    /// lists only windows, so the host shows the rest as popups.
    func reportWindows() {
        guard let pid = appPid(), AXIsProcessTrusted() else { return }
        let app = AXUIElementCreateApplication(pid)
        let ids: [CGWindowID] = ((ax(app, kAXWindowsAttribute) as? [AXUIElement]) ?? []).compactMap { w in
            var id: CGWindowID = 0
            return _AXUIElementGetWindow(w, &id) == .success && id != 0 ? id : nil
        }.sorted()
        let line = json(ids)
        if line != lastWindows {
            lastWindows = line
            say("windows \(line)")
        }
    }

    /// Only what is on the guest's display is captured, and each Linux window shows its guest
    /// window wherever it is: keep the app's normal windows whole on the display.
    func keepOnScreen(_ content: SCShareableContent) {
        let normal = captured(of: app, in: content).filter { $0.windowLayer == 0 && $0.frame.width > 40 }
        still = still.filter { id, _ in normal.contains { $0.windowID == id } }
        for w in normal {
            let (last, n) = still[w.windowID] ?? (.null, 0)
            let ticks = w.frame == last ? n + 1 : 0
            still[w.windowID] = (w.frame, ticks)
            guard ticks >= 2,
                  let d = content.displays.first(where: { $0.frame.intersects(w.frame) }) ?? content.displays.first,
                  let origin = onScreenOrigin(of: w.frame, on: d), let pid = w.owningApplication?.processID else {
                continue
            }
            if !moveWindow(pid: pid, frame: w.frame, to: origin), !warnedAX {
                warnedAX = true
                fputs("cannot move window \(w.windowID) on screen (Accessibility trusted: \(AXIsProcessTrusted()))\n", stderr)
            }
            still[w.windowID] = (w.frame, 0)
        }
    }
}

func streamApp(_ app: String, commands: String?) async -> Never {
    // The host's commands, one per line from a FIFO the host writes through ssh. Opened for
    // reading and writing, so the open waits for no writer and a writer's end is no EOF.
    if let path = commands {
        Thread.detachNewThread {
            let fd = open(path, O_RDWR)
            guard fd >= 0, let f = fdopen(fd, "r") else {
                fputs("cannot open the commands FIFO \(path)\n", stderr)
                return
            }
            var line: UnsafeMutablePointer<CChar>? = nil
            var cap = 0
            // One command at a time: a menu opened to be read must be closed before the next.
            while getline(&line, &cap, f) > 0 {
                let text = String(cString: line!).trimmingCharacters(in: .whitespacesAndNewlines)
                let done = DispatchSemaphore(value: 0)
                Task {
                    await command(text)
                    done.signal()
                }
                done.wait()
            }
        }
    }
    streamedApp = app
    // The menu bar changes with the app's state (a document window, a tab): watch its titles.
    Thread.detachNewThread {
        while true {
            reportMenuBar()
            Thread.sleep(forTimeInterval: 0.5)
        }
    }
    let capturer = Capturer(app: app)
    while true {
        await capturer.tick()
        try? await Task.sleep(nanoseconds: 50_000_000)
    }
}

// MARK: - Probe

final class Sink: NSObject, SCStreamOutput, SCStreamDelegate {
    var frames = 0
    var surfaces = Set<IOSurfaceID>()

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, let surf = completeSurface(sb) else { return }
        let id = IOSurfaceGetID(surf)
        frames += 1
        surfaces.insert(id)
        let f = IOSurfaceGetPixelFormat(surf)
        let fourcc = String(bytes: [24, 16, 8, 0].map { UInt8((f >> $0) & 0xff) }, encoding: .ascii) ?? "?"
        say("frame \(frames) surface \(id) \(IOSurfaceGetWidth(surf))x\(IOSurfaceGetHeight(surf)) \(fourcc)")
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        say("stopped: \(error)")
    }
}

func probe(_ app: String, seconds: Double) async {
    do {
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true)
        guard let w = mainWindow(of: app, in: content) else {
            say("no on-screen window of \(app); apps: \(Set(content.windows.compactMap { $0.owningApplication?.applicationName }).sorted())")
            exit(1)
        }
        say("window \(w.windowID) \(Int(w.frame.width))x\(Int(w.frame.height)) at \(Int(w.frame.minX)),\(Int(w.frame.minY))")
        let sink = Sink()
        let stream = SCStream(filter: SCContentFilter(desktopIndependentWindow: w),
                              configuration: configuration(for: w), delegate: sink)
        try stream.addStreamOutput(sink, type: .screen, sampleHandlerQueue: DispatchQueue(label: "frames"))
        try await stream.startCapture()
        try await Task.sleep(nanoseconds: UInt64(seconds * 1e9))
        try await stream.stopCapture()
        say("done: \(sink.frames) frames in \(seconds) s over \(sink.surfaces.count) surfaces \(sink.surfaces.sorted())")
    } catch {
        say("error: \(error)")
        exit(1)
    }
}

// MARK: - Entry

/// Called by FerryProbe.app's loader on the main thread.
@_cdecl("ferry_main")
public func ferryMain(_ argc: Int32, _ argv: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>) -> Int32 {
    // Connects to the window server; ScreenCaptureKit asserts without it.
    _ = NSApplication.shared
    let args = Array(CommandLine.arguments.dropFirst())
    Task {
        if args.first == "--stream", args.count >= 2 {
            let commands = args.firstIndex(of: "--commands").flatMap { $0 + 1 < args.count ? args[$0 + 1] : nil }
            await streamApp(args[1], commands: commands)
        } else if args.first == "--quit", args.count >= 2 {
            // Asks the app to quit as the Dock's Quit does (it may ask to save first): no Apple
            // Event, so no Automation prompt.
            for a in NSWorkspace.shared.runningApplications where a.localizedName == args[1] {
                a.terminate()
            }
        } else if let app = args.first {
            await probe(app, seconds: args.count >= 2 ? Double(args[1]) ?? 5 : 5)
        } else {
            say("usage: --stream <App Name> | --quit <App Name> | <App Name> [seconds]")
            exit(2)
        }
        exit(0)
    }
    dispatchMain()
}
