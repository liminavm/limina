// What is left on screen of a window closed N ms after it was asked to enter fullscreen.
import AppKit
let app = NSApplication.shared
app.setActivationPolicy(.regular)
func spin(_ s: Double) {
  let end = Date(timeIntervalSinceNow: s)
  while Date() < end {
    if let e = app.nextEvent(matching: .any, until: min(end, Date(timeIntervalSinceNow: 0.02)), inMode: .default, dequeue: true) { app.sendEvent(e) }
  }
}
var log: [String] = []
let t0 = Date()
let c = NotificationCenter.default
for n in [NSWindow.willEnterFullScreenNotification, NSWindow.didEnterFullScreenNotification,
          NSWindow.willExitFullScreenNotification, NSWindow.didExitFullScreenNotification] {
  c.addObserver(forName: n, object: nil, queue: nil) { _ in
    log.append(n.rawValue.replacingOccurrences(of: "NSWindow", with: "").replacingOccurrences(of: "Notification", with: "")) }
}
func left(_ num: Int) -> String {
  let l = CGWindowListCopyWindowInfo([.optionAll], kCGNullWindowID) as! [[String: Any]]
  guard let w = l.first(where: { $0["kCGWindowNumber"] as? Int == num }) else { return "gone" }
  let b = w["kCGWindowBounds"] as! [String: Any]
  return "LISTED onscreen=\(w["kCGWindowIsOnscreen"] ?? 0) \(b["Width"]!)x\(b["Height"]!)"
}
// how: close | out+close | deferred (close once the change has ended)
func run(_ how: String, _ ms: Int, _ side: Double) {
  log = []
  let w = NSWindow(contentRect: NSRect(x: 200, y: 200, width: side, height: side),
                   styleMask: [.titled, .miniaturizable, .resizable], backing: .buffered, defer: false)
  w.isReleasedWhenClosed = false
  w.title = "probe"
  w.collectionBehavior = .fullScreenPrimary
  w.orderFront(nil)
  let num = w.windowNumber
  if ms >= 0 { w.toggleFullScreen(nil); spin(Double(ms) / 1000) }
  let fs = w.styleMask.contains(.fullScreen)
  switch how {
  case "out+close": w.orderOut(nil); w.close()
  case "deferred":
    let end = Date(timeIntervalSinceNow: 3)
    while !log.contains("DidEnterFullScreen") && Date() < end { spin(0.02) }
    w.close()
  default: w.close()
  }
  let at = log.joined(separator: ",")
  spin(2)
  print("\(how) after \(ms) ms side \(Int(side)): fullscreen-mask=\(fs) visible=\(w.isVisible) window \(left(num)) | before close: \(at) | all: \(log.joined(separator: ","))")
  fflush(stdout)
  if w.isVisible || left(num) != "gone" { w.orderOut(nil); w.close(); spin(1); print("   closed again: \(left(num))") }
}
app.finishLaunching(); app.activate(ignoringOtherApps: true); spin(1)
run("close", -1, 64)
run("close", 2500, 64)
for ms in [20, 300] { run("close", ms, 64) }
run("out+close", 300, 64)
run("deferred", 300, 64)
