// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
//
// Synthetic mouse clicks for driving the control center in a test (docs/ui-test-plan.md).
// scripts/ui/click compiles this once into target/ui-click and runs it.
//
//   click <capture-stem> <px> <py> [count] [right]   a pixel of a LIMINA_CENTER_CAPTURE image:
//                                                    <capture-stem> is the path without .png,
//                                                    whose .json gives the window's frame
//   click --screen <x> <y> [count] [right]            a point on screen, origin top left
//
// count 2 is a double click. Posting HID events needs the Accessibility grant for the terminal
// that runs this; without it the events vanish silently.
import CoreGraphics
import Foundation

func fail(_ why: String) -> Never {
  FileHandle.standardError.write((why + "\n").data(using: .utf8)!)
  exit(2)
}

var args = Array(CommandLine.arguments.dropFirst())
guard args.count >= 3 else {
  fail("usage: click <capture-stem> <px> <py> [count] [right] | click --screen <x> <y> [count] [right]")
}
var point: CGPoint
if args[0] == "--screen" {
  guard let x = Double(args[1]), let y = Double(args[2]) else { fail("bad point") }
  point = CGPoint(x: x, y: y)
} else {
  let json = URL(fileURLWithPath: args[0] + ".json")
  guard let data = try? Data(contentsOf: json),
    let o = try? JSONSerialization.jsonObject(with: data) as? [String: Double],
    let wx = o["x"], let wy = o["y"], let scale = o["scale"]
  else { fail("cannot read \(json.path)") }
  guard let px = Double(args[1]), let py = Double(args[2]) else { fail("bad pixel") }
  point = CGPoint(x: wx + px / scale, y: wy + py / scale)
}
args.removeFirst(3)
let clicks = args.first.flatMap { Int($0) } ?? 1
let right = args.contains("right")

let down: CGEventType = right ? .rightMouseDown : .leftMouseDown
let up: CGEventType = right ? .rightMouseUp : .leftMouseUp
let button: CGMouseButton = right ? .right : .left
CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: point, mouseButton: button)?
  .post(tap: .cghidEventTap)
usleep(100_000)
for i in 1...max(clicks, 1) {
  for type in [down, up] {
    let e = CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: point, mouseButton: button)!
    e.setIntegerValueField(.mouseEventClickState, value: Int64(i))
    e.post(tap: .cghidEventTap)
    usleep(type == down ? 30_000 : 60_000)
  }
}
print("clicked \(Int(point.x)),\(Int(point.y))")
