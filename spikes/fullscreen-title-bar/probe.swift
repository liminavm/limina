// probe <seconds> [chain]: two plain windows go fullscreen, one per display; the pointer is then
// pushed to the top of the second display twice, and each time it says how long the second window's
// title bar was out (about 3500 ms is all of the push; 0 is the fault).
//
// The second window starts <seconds> after the first, or with "chain" that long after the first
// has finished. Needs two displays and Accessibility for the terminal; it moves the pointer.
import AppKit

let gap = Double(CommandLine.arguments[1])!, chain = CommandLine.arguments.contains("chain")

final class App: NSObject, NSApplicationDelegate, NSWindowDelegate {
  var ws: [NSWindow] = []
  func after(_ t: Double, _ f: @escaping () -> Void) {
    DispatchQueue.main.asyncAfter(deadline: .now() + t, execute: f)
  }
  func applicationDidFinishLaunching(_ n: Notification) {
    for (i, s) in NSScreen.screens.prefix(2).enumerated() {
      let r = NSRect(x: s.frame.midX - 300, y: s.frame.midY - 200, width: 600, height: 400)
      let w = NSWindow(contentRect: r, styleMask: [.titled, .miniaturizable, .resizable], backing: .buffered, defer: false)
      w.isReleasedWhenClosed = false
      w.title = "probe \(i)"
      w.collectionBehavior = [.fullScreenPrimary]
      w.backgroundColor = i == 0 ? .systemBlue : .systemGreen
      w.delegate = self
      ws.append(w)
      if i == 0 { w.makeKeyAndOrderFront(nil) } else { w.orderFront(nil) }
      w.setFrame(r, display: true)
    }
    NSApp.activate(ignoringOtherApps: true)
    after(1) { self.ws[0].toggleFullScreen(nil) }
    if !chain { after(1 + gap) { self.ws[1].toggleFullScreen(nil) } }
    after(6) { self.ws[0].makeKeyAndOrderFront(nil) }
    after(7) { self.push(0) }
  }
  func windowDidEnterFullScreen(_ n: Notification) {
    if chain, n.object as? NSWindow === ws[0] { after(gap) { self.ws[1].toggleFullScreen(nil) } }
  }
  func push(_ n: Int) {
    if n == 2 { ws.forEach { $0.toggleFullScreen(nil) }; after(2) { exit(0) }; return }
    let f = ws[1].screen!.frame, top = NSScreen.screens[0].frame.height - f.maxY, x = f.midX + 150
    DispatchQueue.global().async {
      func move(_ y: Double, _ dy: Double) {
        let e = CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: CGPoint(x: x, y: y), mouseButton: .left)!
        e.setDoubleValueField(.mouseEventDeltaY, value: dy)
        e.post(tap: .cghidEventTap)
        usleep(12000)
      }
      move(top + 450, 0)
      usleep(500_000)
      for k in 0..<40 { move(top + 450 - Double(k) * 11.5, -11) }
      for _ in 0..<150 { move(top, -6) }
      usleep(900_000)
      for k in 0..<60 { move(top + Double(k) * 7.5, 7) }
    }
    var out = 0, ticks = 0
    Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { timer in
      ticks += 1
      // The title bar is a window of its own; only the server knows whether it shows.
      let l = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as! [[String: Any]]
      for w in l where (w["kCGWindowOwnerPID"] as! Int32) == getpid() {
        let b = CGRect(dictionaryRepresentation: w["kCGWindowBounds"] as! CFDictionary)!
        if b.midX >= f.minX, b.midX <= f.maxX, b.height < 70, b.minY >= top, (w["kCGWindowAlpha"] as! NSNumber).doubleValue > 0 { out += 50 }
      }
      if ticks == 110 { timer.invalidate(); print("push \(n + 1): title bar out for about \(out) ms"); self.push(n + 1) }
    }
  }
}
let app = App()
setbuf(stdout, nil)
NSApplication.shared.setActivationPolicy(.regular)
NSApp.delegate = app
NSApp.run()
