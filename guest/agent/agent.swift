// CoreFerry guest agent, built as libferry.dylib and run by FerryProbe.app (loader.c), which holds
// the Screen Recording permission.
//
// It captures an app's main window with ScreenCaptureKit (desktopIndependentWindow: the window
// alone, whole even when covered) and names each finished frame's IOSurface on stdout. The host
// reads that surface's pixels straight from reims-vgpu by its id, so no pixels cross here.
//
//   open FerryProbe.app --args --stream <App Name>
//       one line per frame:   frame <window id> <surface id> <width> <height>
//       and when it changes:  window <window id> <x> <y> <width> <height>   (points)
//                             gone                                          (no window to capture)
//   open FerryProbe.app --args <App Name> [seconds]
//       the probe: prints each frame's surface, then a summary.
import AppKit
import CoreMedia
import CoreVideo
import Foundation
import IOSurface
import ScreenCaptureKit

func say(_ s: String) {
    fputs(s + "\n", stdout)
    fflush(stdout)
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

func configuration(for w: SCWindow) -> SCStreamConfiguration {
    let scale = backingScale()
    let cfg = SCStreamConfiguration()
    cfg.width = max(1, Int((w.frame.width * scale).rounded()))
    cfg.height = max(1, Int((w.frame.height * scale).rounded()))
    cfg.pixelFormat = kCVPixelFormatType_32BGRA
    cfg.minimumFrameInterval = CMTime(value: 1, timescale: 120)
    cfg.showsCursor = false
    cfg.ignoreShadowsSingleWindow = true
    // Deep enough that a surface the host is still reading is not drawn into again at once.
    cfg.queueDepth = 6
    return cfg
}

// MARK: - Streaming

final class Streamer: NSObject, SCStreamOutput, SCStreamDelegate {
    let app: String
    var stream: SCStream?
    var window: SCWindow?
    /// The window's last told frame, in points.
    var told: CGRect = .null
    let queue = DispatchQueue(label: "frames")
    /// The window id frames are named with, read on the frames' queue.
    var windowID: CGWindowID = 0

    init(app: String) { self.app = app }

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, let surf = completeSurface(sb) else { return }
        say("frame \(windowID) \(IOSurfaceGetID(surf)) \(IOSurfaceGetWidth(surf)) \(IOSurfaceGetHeight(surf))")
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        fputs("stream stopped: \(error)\n", stderr)
        Task { await self.stop() }
    }

    func stop() async {
        if let s = stream {
            stream = nil
            try? await s.stopCapture()
        }
        window = nil
    }

    /// Follows the app's main window: starts a stream on a new one, resizes the stream with the
    /// window, and stops where there is none.
    func tick() async {
        guard let content = try? await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true) else {
            return
        }
        guard let w = mainWindow(of: app, in: content) else {
            if window != nil {
                await stop()
                told = .null
                say("gone")
            }
            return
        }
        if w.frame != told {
            told = w.frame
            say("window \(w.windowID) \(Int(w.frame.minX)) \(Int(w.frame.minY)) \(Int(w.frame.width)) \(Int(w.frame.height))")
        }
        if let current = window, current.windowID == w.windowID, let s = stream {
            if current.frame.size != w.frame.size {
                window = w
                try? await s.updateConfiguration(configuration(for: w))
            }
            return
        }
        await stop()
        let s = SCStream(filter: SCContentFilter(desktopIndependentWindow: w),
                         configuration: configuration(for: w), delegate: self)
        do {
            try s.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
            queue.sync { windowID = w.windowID }
            try await s.startCapture()
            stream = s
            window = w
        } catch {
            fputs("capture of window \(w.windowID) refused: \(error)\n", stderr)
        }
    }
}

func streamApp(_ app: String) async -> Never {
    let streamer = Streamer(app: app)
    while true {
        await streamer.tick()
        try? await Task.sleep(nanoseconds: 100_000_000)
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
            await streamApp(args[1])
        } else if let app = args.first {
            await probe(app, seconds: args.count >= 2 ? Double(args[1]) ?? 5 : 5)
        } else {
            say("usage: --stream <App Name> | <App Name> [seconds]")
            exit(2)
        }
        exit(0)
    }
    dispatchMain()
}
