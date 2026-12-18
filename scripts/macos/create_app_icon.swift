import AppKit

func drawIcon(size: Int) throws -> Data {
    let s = CGFloat(size)
    let image = NSImage(size: NSSize(width: s, height: s))
    image.lockFocus()

    func p(_ x: CGFloat, _ y: CGFloat) -> NSPoint {
        NSPoint(x: x * s, y: y * s)
    }

    NSColor.white.setFill()
    NSBezierPath(
        roundedRect: NSRect(x: 0.02*s, y: 0.02*s, width: 0.96*s, height: 0.96*s),
        xRadius: 0.22*s,
        yRadius: 0.22*s
    ).fill()

    NSColor.black.setFill()

    let head = NSBezierPath()
    head.move(to: p(0.18, 0.36))
    head.line(to: p(0.13, 0.88))
    head.line(to: p(0.43, 0.70))
    head.curve(to: p(0.57, 0.70),
               controlPoint1: p(0.47, 0.73),
               controlPoint2: p(0.53, 0.73))
    head.line(to: p(0.87, 0.88))
    head.line(to: p(0.82, 0.36))
    head.curve(to: p(0.18, 0.36),
               controlPoint1: p(0.82, 0.13),
               controlPoint2: p(0.18, 0.13))
    head.close()
    head.fill()

    NSColor.white.setFill()

    let face = NSBezierPath()
    face.move(to: p(0.25, 0.42))
    face.curve(to: p(0.50, 0.22),
               controlPoint1: p(0.28, 0.22),
               controlPoint2: p(0.40, 0.18))
    face.curve(to: p(0.75, 0.42),
               controlPoint1: p(0.60, 0.18),
               controlPoint2: p(0.72, 0.22))
    face.curve(to: p(0.68, 0.60),
               controlPoint1: p(0.76, 0.52),
               controlPoint2: p(0.75, 0.58))
    face.curve(to: p(0.50, 0.65),
               controlPoint1: p(0.62, 0.64),
               controlPoint2: p(0.56, 0.66))
    face.curve(to: p(0.32, 0.60),
               controlPoint1: p(0.44, 0.66),
               controlPoint2: p(0.38, 0.64))
    face.curve(to: p(0.25, 0.42),
               controlPoint1: p(0.25, 0.58),
               controlPoint2: p(0.24, 0.52))
    face.close()
    face.fill()

    NSColor.black.setFill()

    for x in [CGFloat(0.37), CGFloat(0.555)] {
        NSBezierPath(ovalIn: NSRect(x: x*s, y: 0.46*s, width: 0.075*s, height: 0.09*s)).fill()
    }

    let nose = NSBezierPath()
    nose.move(to: p(0.46, 0.39))
    nose.line(to: p(0.54, 0.39))
    nose.line(to: p(0.50, 0.35))
    nose.close()
    nose.fill()

    let mouth = NSBezierPath()
    mouth.lineWidth = max(1, s * 0.012)
    mouth.lineCapStyle = .round
    mouth.move(to: p(0.50, 0.35))
    mouth.line(to: p(0.50, 0.31))
    mouth.curve(to: p(0.43, 0.29),
                controlPoint1: p(0.48, 0.29),
                controlPoint2: p(0.45, 0.28))
    mouth.move(to: p(0.50, 0.31))
    mouth.curve(to: p(0.57, 0.29),
                controlPoint1: p(0.55, 0.28),
                controlPoint2: p(0.52, 0.29))
    mouth.stroke()

    image.unlockFocus()

    guard let tiff = image.tiffRepresentation,
          let bitmap = NSBitmapImageRep(data: tiff),
          let png = bitmap.representation(using: .png, properties: [:]) else {
        throw NSError(domain: "KatzIcon", code: 1)
    }

    return png
}

let output = URL(fileURLWithPath: CommandLine.arguments[1])
try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)

let sizes: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024)
]

for (name, size) in sizes {
    try drawIcon(size: size).write(
        to: output.appendingPathComponent(name),
        options: .atomic
    )
}

print("Generated Katz Browser icon set.")
