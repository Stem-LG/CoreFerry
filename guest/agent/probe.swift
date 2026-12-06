// CoreFerry capture probe: captures one app's window with ScreenCaptureKit
// (desktopIndependentWindow: the window alone, whole even when covered) and prints, per frame,
// the IOSurface it arrived in. The host matches those ids against reims-vgpu's surface table.
//
// Built as libferry.dylib and run by FerryProbe.app (loader.c).
// Usage: open FerryProbe.app --args <App Name> [seconds]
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

final class Sink: NSObject, SCStreamOutput, SCStreamDelegate {
    var frames = 0
    var surfaces = Set<IOSurfaceID>()

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, let pb = sb.imageBuffer else { return }
        // Only complete frames carry new pixels; idle/blank ones repeat the last.
        guard let infos = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false)
                as? [[SCStreamFrameInfo: Any]],
              let raw = infos.first?[.status] as? Int,
              SCFrameStatus(rawValue: raw) == .complete else { return }
        guard let surf = CVPixelBufferGetIOSurface(pb)?.takeUnretainedValue() else { return }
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

func run() async {
    let args = CommandLine.arguments
    guard args.count >= 2 else { say("usage: ferry-probe <App Name> [seconds]"); exit(2) }
    let app = args[1]
    let seconds = args.count >= 3 ? Double(args[2]) ?? 5 : 5
    do {
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true)
        guard let w = content.windows.first(where: {
            $0.owningApplication?.applicationName == app && $0.windowLayer == 0 && $0.frame.width > 40
        }) else {
            say("no on-screen window of \(app); apps: \(Set(content.windows.compactMap { $0.owningApplication?.applicationName }).sorted())")
            exit(1)
        }
        say("window \(w.windowID) \(Int(w.frame.width))x\(Int(w.frame.height)) at \(Int(w.frame.minX)),\(Int(w.frame.minY))")
        let filter = SCContentFilter(desktopIndependentWindow: w)
        let cfg = SCStreamConfiguration()
        cfg.width = Int(w.frame.width)
        cfg.height = Int(w.frame.height)
        cfg.pixelFormat = kCVPixelFormatType_32BGRA
        cfg.minimumFrameInterval = CMTime(value: 1, timescale: 60)
        cfg.showsCursor = false
        cfg.ignoreShadowsSingleWindow = true
        cfg.queueDepth = 4
        let sink = Sink()
        let stream = SCStream(filter: filter, configuration: cfg, delegate: sink)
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

// Called by FerryProbe.app's loader on the main thread.
@_cdecl("ferry_main")
public func ferryMain(_ argc: Int32, _ argv: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>) -> Int32 {
    // Connects to the window server; ScreenCaptureKit asserts without it.
    _ = NSApplication.shared
    Task {
        await run()
        exit(0)
    }
    dispatchMain()
}
