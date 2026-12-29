#!/usr/bin/env node
/**
 * Deterministically builds `build/icons/sync-test.icns` from read-only
 * `build/icons/icon.icns` for `Quill Sync Test.app` only.
 *
 * Approved Pencil design (`quill/desktop/specs/370-sync-test-icon.pen`, A — Amber T):
 * - Preserves the original icon artwork, colors, and macOS tile spacing (3/32 margin,
 *   13/16 visible purple tile) untouched outside the badge.
 * - In the visible purple tile's 100x100 coordinates: lower-right circle center (84, 84),
 *   outer radius 16 with inner 2-unit rim `#2B1F62`, inner fill `#FFC44D`, and `T` glyph
 *   in `#2B1F62`: `M 76.5 76 H 91.5 V 80 H 86.3 V 92 H 81.7 V 80 H 76.5 Z`.
 * - At 16pt (`icon_16x16.png` 1x and `icon_16x16@2x.png` 2x): amber dot only (~5pt
 *   diameter including 1pt `#2B1F62` rim, 3pt `#FFC44D` core, tangent to bottom-right
 *   edge of the visible tile).
 */

import console from "node:console";
import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

if (process.platform !== "darwin") {
  throw new Error("generate-sync-test-icon.mjs is macOS-only");
}

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const sourceIcns = path.join(repoRoot, "build", "icons", "icon.icns");
const outputIcns = path.join(repoRoot, "build", "icons", "sync-test.icns");

function sha256File(filePath) {
  return crypto.createHash("sha256").update(fs.readFileSync(filePath)).digest("hex");
}

const SWIFT_RENDERER = `
import Foundation
import ImageIO
import CoreGraphics

let args = CommandLine.arguments
precondition(args.count == 3, "Usage: swift - <srcIconsetDir> <dstIconsetDir>")
let srcSet = args[1]
let dstSet = args[2]
let fm = FileManager.default
try fm.createDirectory(atPath: dstSet, withIntermediateDirectories: true)

let srgb = CGColorSpace(name: CGColorSpace.sRGB)!
let amber = CGColor(colorSpace: srgb, components: [255.0 / 255.0, 196.0 / 255.0, 77.0 / 255.0, 1.0])!
let ink = CGColor(colorSpace: srgb, components: [43.0 / 255.0, 31.0 / 255.0, 98.0 / 255.0, 1.0])!

let expectedSlices: [String: Int] = [
    "icon_16x16.png": 16,
    "icon_16x16@2x.png": 32,
    "icon_32x32.png": 32,
    "icon_32x32@2x.png": 64,
    "icon_128x128.png": 128,
    "icon_128x128@2x.png": 256,
    "icon_256x256.png": 256,
    "icon_256x256@2x.png": 512,
    "icon_512x512.png": 512,
    "icon_512x512@2x.png": 1024,
]

let files = try fm.contentsOfDirectory(atPath: srcSet).filter { $0.hasSuffix(".png") }.sorted()
precondition(Set(files) == Set(expectedSlices.keys), "Unexpected source iconset slices: \\(files)")

for name in files {
    let inUrl = URL(fileURLWithPath: srcSet).appendingPathComponent(name)
    guard let src = CGImageSourceCreateWithURL(inUrl as CFURL, nil),
          let img = CGImageSourceCreateImageAtIndex(src, 0, nil) else {
        fatalError("Failed to decode \\(name)")
    }
    let w = img.width
    let h = img.height
    let expectedDim = expectedSlices[name]!
    precondition(w == expectedDim && h == expectedDim, "Unexpected dimensions for \\(name): \\(w)x\\(h)")

    let ctx = CGContext(
        data: nil,
        width: w,
        height: h,
        bitsPerComponent: 8,
        bytesPerRow: 0,
        space: srgb,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    )!
    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)
    ctx.interpolationQuality = .high
    ctx.draw(img, in: CGRect(x: 0, y: 0, width: w, height: h))

    // Flip to top-left SVG/Pencil coordinates inside the visible purple tile
    // (macOS icon margin = 3/32, visible tile = 13/16 of canvas).
    ctx.saveGState()
    ctx.translateBy(x: 0, y: CGFloat(h))
    ctx.scaleBy(x: 1, y: -1)

    let tileOrigin = CGFloat(w) * 3.0 / 32.0
    let tileSize = CGFloat(w) * 13.0 / 16.0
    let tileEnd = tileOrigin + tileSize

    if name == "icon_16x16.png" || name == "icon_16x16@2x.png" {
        let scale: CGFloat = (name == "icon_16x16@2x.png") ? 2.0 : 1.0
        let outerR: CGFloat = 2.5 * scale
        let innerR: CGFloat = 1.5 * scale
        let cx = tileEnd - outerR
        let cy = tileEnd - outerR

        ctx.setFillColor(ink)
        ctx.fillEllipse(in: CGRect(x: cx - outerR, y: cy - outerR, width: outerR * 2, height: outerR * 2))
        ctx.setFillColor(amber)
        ctx.fillEllipse(in: CGRect(x: cx - innerR, y: cy - innerR, width: innerR * 2, height: innerR * 2))
    } else {
        ctx.translateBy(x: tileOrigin, y: tileOrigin)
        let s = tileSize / 100.0
        ctx.scaleBy(x: s, y: s)

        // Outer circle r=16 at (84, 84) in #2B1F62 with inner r=14 in #FFC44D (inner 2-unit rim).
        ctx.setFillColor(ink)
        ctx.fillEllipse(in: CGRect(x: 68.0, y: 68.0, width: 32.0, height: 32.0))
        ctx.setFillColor(amber)
        ctx.fillEllipse(in: CGRect(x: 70.0, y: 70.0, width: 28.0, height: 28.0))

        // T glyph: M 76.5 76 H 91.5 V 80 H 86.3 V 92 H 81.7 V 80 H 76.5 Z
        let tPath = CGMutablePath()
        tPath.move(to: CGPoint(x: 76.5, y: 76.0))
        tPath.addLine(to: CGPoint(x: 91.5, y: 76.0))
        tPath.addLine(to: CGPoint(x: 91.5, y: 80.0))
        tPath.addLine(to: CGPoint(x: 86.3, y: 80.0))
        tPath.addLine(to: CGPoint(x: 86.3, y: 92.0))
        tPath.addLine(to: CGPoint(x: 81.7, y: 92.0))
        tPath.addLine(to: CGPoint(x: 81.7, y: 80.0))
        tPath.addLine(to: CGPoint(x: 76.5, y: 80.0))
        tPath.closeSubpath()
        ctx.setFillColor(ink)
        ctx.addPath(tPath)
        ctx.fillPath()
    }
    ctx.restoreGState()

    let outImg = ctx.makeImage()!
    let outUrl = URL(fileURLWithPath: dstSet).appendingPathComponent(name)
    guard let dst = CGImageDestinationCreateWithURL(outUrl as CFURL, "public.png" as CFString, 1, nil) else {
        fatalError("Failed to create destination for \\(name)")
    }
    CGImageDestinationAddImage(dst, outImg, nil)
    precondition(CGImageDestinationFinalize(dst), "Failed to finalize \\(name)")
}
`;

const SWIFT_VERIFIER = `
import Foundation
import ImageIO
import CoreGraphics

let args = CommandLine.arguments
precondition(args.count == 4, "Usage: swift - <origIconsetDir> <dstIconsetDir> <roundtripIconsetDir>")
let origSet = args[1]
let dstSet = args[2]
let rtSet = args[3]
let fm = FileManager.default
let srgb = CGColorSpace(name: CGColorSpace.sRGB)!

func decodeRGBA(_ path: String) -> (Int, Int, [UInt8]) {
    let url = URL(fileURLWithPath: path)
    let src = CGImageSourceCreateWithURL(url as CFURL, nil)!
    let img = CGImageSourceCreateImageAtIndex(src, 0, nil)!
    let w = img.width, h = img.height
    var data = [UInt8](repeating: 0, count: w * h * 4)
    let ctx = CGContext(
        data: &data,
        width: w,
        height: h,
        bitsPerComponent: 8,
        bytesPerRow: w * 4,
        space: srgb,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    )!
    ctx.draw(img, in: CGRect(x: 0, y: 0, width: w, height: h))
    return (w, h, data)
}

func px(_ data: [UInt8], _ w: Int, _ x: Int, _ y: Int) -> (Int, Int, Int, Int) {
    let i = (y * w + x) * 4
    return (Int(data[i]), Int(data[i + 1]), Int(data[i + 2]), Int(data[i + 3]))
}

func isNear(_ c: (Int, Int, Int, Int), _ r: Int, _ g: Int, _ b: Int, tol: Int) -> Bool {
    return c.3 >= 240 && abs(c.0 - r) <= tol && abs(c.1 - g) <= tol && abs(c.2 - b) <= tol
}

let origFiles = try fm.contentsOfDirectory(atPath: origSet).filter { $0.hasSuffix(".png") }.sorted()
let rtFiles = try fm.contentsOfDirectory(atPath: rtSet).filter { $0.hasSuffix(".png") }.sorted()
precondition(origFiles == rtFiles && rtFiles.count == 10, "Roundtrip iconset mismatch: \\(rtFiles)")

for name in rtFiles {
    let (ow, oh, oData) = decodeRGBA("\\(origSet)/\\(name)")
    let (dw, dh, dData) = decodeRGBA("\\(dstSet)/\\(name)")
    let (rw, rh, rData) = decodeRGBA("\\(rtSet)/\\(name)")
    precondition(ow == dw && oh == dh && ow == rw && oh == rh, "Size mismatch for \\(name)")

    // Verify rendered PNG preserves original upper-left artwork bit-exactly, and
    // round-tripped ICNS preserves all opaque/transparent upper-left pixels bit-exactly
    // (legacy 16x16/32x32 ICNS chunks re-quantize semi-transparent border alpha).
    var maxDstDiff = 0
    var maxRtOpaqueDiff = 0
    for y in 0..<(rh / 2) {
        for x in 0..<(rw / 2) {
            let o = px(oData, ow, x, y)
            let d = px(dData, dw, x, y)
            let r = px(rData, rw, x, y)
            maxDstDiff = max(maxDstDiff, abs(o.0 - d.0), abs(o.1 - d.1), abs(o.2 - d.2), abs(o.3 - d.3))
            if o.3 == 255 || o.3 == 0 {
                maxRtOpaqueDiff = max(maxRtOpaqueDiff, abs(o.0 - r.0), abs(o.1 - r.1), abs(o.2 - r.2), abs(o.3 - r.3))
            }
        }
    }
    precondition(maxDstDiff == 0, "Original upper-left artwork altered before icns in \\(name): maxDiff=\\(maxDstDiff)")
    precondition(maxRtOpaqueDiff == 0, "Original opaque/transparent upper-left artwork altered after icns in \\(name): maxDiff=\\(maxRtOpaqueDiff)")

    let tileOrigin = Double(rw) * 3.0 / 32.0
    let tileSize = Double(rw) * 13.0 / 16.0
    let tileEnd = tileOrigin + tileSize

    if name == "icon_16x16.png" || name == "icon_16x16@2x.png" {
        let scale = (name == "icon_16x16@2x.png") ? 2.0 : 1.0
        let cx = Int((tileEnd - 2.5 * scale).rounded(.down))
        let cy = Int((tileEnd - 2.5 * scale).rounded(.down))
        let center = px(rData, rw, cx, cy)
        precondition(isNear(center, 255, 196, 77, tol: 20), "16pt dot center not amber in \\(name): \\(center)")
    } else if rw >= 64 {
        let toPx = { (u: Double) -> Int in Int((tileOrigin + u / 100.0 * tileSize).rounded(.down)) }
        let stem = px(rData, rw, toPx(84.0), toPx(84.0))
        let leftAmber = px(rData, rw, toPx(78.0), toPx(86.0))
        let rightAmber = px(rData, rw, toPx(90.0), toPx(86.0))
        let topRim = px(rData, rw, toPx(84.0), toPx(69.0))
        precondition(isNear(stem, 43, 31, 98, tol: 25), "T stem center not ink in \\(name): \\(stem)")
        precondition(isNear(leftAmber, 255, 196, 77, tol: 20), "Badge left field not amber in \\(name): \\(leftAmber)")
        precondition(isNear(rightAmber, 255, 196, 77, tol: 20), "Badge right field not amber in \\(name): \\(rightAmber)")
        if rw >= 128 {
            precondition(isNear(topRim, 43, 31, 98, tol: 25), "Badge top rim not ink in \\(name): \\(topRim)")
        } else {
            // At 64x64 the 2-unit rim is ~1.04px wide and antialiases against the purple tile.
            precondition(topRim.3 == 255 && topRim.0 < 100 && topRim.1 < 90 && topRim.2 < 170, "Badge top rim missing in \\(name): \\(topRim)")
        }
    } else {
        // 32x32 (32pt@1x): verify amber badge presence and dark T ink inside lower-right badge.
        let toPx = { (u: Double) -> Int in Int((tileOrigin + u / 100.0 * tileSize).rounded(.down)) }
        var amberPixels = 0
        var inkPixels = 0
        for y in toPx(72.0)...toPx(96.0) {
            for x in toPx(72.0)...toPx(96.0) {
                let c = px(rData, rw, x, y)
                if c.0 > 200 && c.1 > 150 && c.2 < 120 { amberPixels += 1 }
                if c.0 < 110 && c.1 < 95 && c.2 > 60 && c.2 < 160 { inkPixels += 1 }
            }
        }
        precondition(amberPixels >= 10 && inkPixels >= 4, "32x32 badge/T missing in \\(name): amber=\\(amberPixels) ink=\\(inkPixels)")
    }
}
`;

const sourceShaBefore = sha256File(sourceIcns);
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "quill-sync-test-icon-"));

try {
  const srcSet = path.join(tmpDir, "src.iconset");
  const dstSet = path.join(tmpDir, "dst.iconset");
  const rtSet = path.join(tmpDir, "roundtrip.iconset");

  execFileSync("/usr/bin/iconutil", ["--convert", "iconset", sourceIcns, "-o", srcSet], {
    stdio: "inherit",
  });
  execFileSync("/usr/bin/swift", ["-", srcSet, dstSet], {
    input: SWIFT_RENDERER,
    stdio: ["pipe", "inherit", "inherit"],
  });
  execFileSync("/usr/bin/iconutil", ["--convert", "icns", dstSet, "-o", outputIcns], {
    stdio: "inherit",
  });
  execFileSync("/usr/bin/iconutil", ["--convert", "iconset", outputIcns, "-o", rtSet], {
    stdio: "inherit",
  });
  execFileSync("/usr/bin/swift", ["-", srcSet, dstSet, rtSet], {
    input: SWIFT_VERIFIER,
    stdio: ["pipe", "inherit", "inherit"],
  });

  const sourceShaAfter = sha256File(sourceIcns);
  const outputSha = sha256File(outputIcns);
  if (sourceShaBefore !== sourceShaAfter) {
    throw new Error("Source build/icons/icon.icns was unexpectedly modified");
  }
  if (outputSha === sourceShaBefore) {
    throw new Error("Generated sync-test.icns unexpectedly matches production icon.icns");
  }

  console.log(
    JSON.stringify(
      {
        sourceIcns,
        sourceSha256: sourceShaAfter,
        outputIcns,
        outputSha256: outputSha,
        outputBytes: fs.statSync(outputIcns).size,
        verifiedSlices: 10,
      },
      null,
      2,
    ),
  );
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
