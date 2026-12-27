# Echo — Logo Guidelines

## 1. The Logo

- **Idea:** Echo's floating speech-to-text pill distilled into a split stepped-pixel hardware mark — a dark chassis with a recessed 3-bar OLED voice pulse separated by a crisp seam from the Signal Orange sliding stop key.
- **Versions:** Horizontal (primary) · Stacked · Symbol-only · Small-size cut (`16–32 px`) · App icon (OLED & Field Aluminum) · Wordmark-only.
- **Where the files live:**
  - `svg/` — Master vector artwork for web, UI, and vector scaling (zero `<text>`, zero filters or rasters).
  - `png/` — High-resolution transparent PNGs (`512`, `1024`, `1200`, `1600 px`) for decks, docs, and social.
  - `web-icons/` — `favicon.ico`, `favicon.svg`, `apple-touch-icon.png`, PWA icons, `site.webmanifest`, and `head-snippet.html`.
  - `windows/` — Multi-resolution `echo.ico` (`16`–`256 px`, using the dedicated small-size cut at `≤ 32 px`) and taskbar reference PNGs.
  - **Print note:** These digital masters use sRGB HEX values. For commercial print, supply vector PDF/EPS converted to the CMYK or spot Pantone specs below (Signal Orange `#FF4A1C` sits outside standard CMYK gamut and prints best as a spot ink).

---

## 2. Clear Space

Keep a clear zone of **1 × `K`** around all four sides of any logo lockup, where **`K`** equals the width of the right action key (`64` units on the `256`-unit symbol grid). No text, borders, badges, or UI chrome may enter this zone.

---

## 3. Minimum Size

| Version | Minimum Screen | Minimum Print | File to use |
| --- | --- | --- | --- |
| Horizontal lockup | `96 px` wide | `24 mm` wide | `svg/echo-horizontal-color.svg` / `-dark.svg` |
| Stacked lockup | `72 px` wide | `18 mm` wide | `svg/echo-stacked-color.svg` / `-dark.svg` |
| Full symbol | `28 px` wide | `8 mm` wide | `svg/echo-symbol-color.svg` / `-dark.svg` |
| Small-size symbol (tray / favicon) | `16 px` wide | `5 mm` wide | `svg/echo-symbol-small-color.svg` / `-dark.svg` |

At **24 px and below** (Windows system tray, browser favicons), always switch to the **small-size cut** (`echo-symbol-small-*`), which snaps every edge to an exact `16×16` integer grid and keeps the right action key solid so nothing blurs or fills in.

---

## 4. Hardware Colour Palette

| Role | Name | HEX | RGB | CMYK (approx.) | Pantone (approx.) | Use |
| --- | --- | --- | --- | --- | --- | --- |
| Primary Ink | **Ink** | `#111113` | `17, 17, 19` | `60, 50, 50, 95` | `Black 6 C` | Primary chassis, wordmark, mono dark |
| Signature Accent | **Signal Orange** | `#FF4A1C` | `255, 74, 28` | `0, 71, 89, 0` | `1655 C` (spot) | Sliding action key ONLY ("live / press") |
| Light Surface | **Field Aluminum** | `#EAE8E1` | `234, 232, 225` | `0, 1, 4, 8` | `Warm Gray 1 C` | Hardware neutral ground, alternate app tile |
| Reversed Ink | **Paper** | `#F2F2F0` | `242, 242, 240` | `0, 0, 1, 5` | `Cool Gray 1 C` | Chassis & wordmark on dark OLED grounds |
| Dark Surface | **OLED Black** | `#0B0C0F` | `11, 12, 15` | `70, 60, 55, 95` | `Black 6 C` | Default app-icon tile, dark UI ground |
| UI Status *(non-logo)* | **OLED Mint** | `#46DE98` | `70, 222, 152` | `68, 0, 32, 13` | `3385 C` | Pasted/success feedback in app UI only |

*Pantone matches are visual approximations — confirm against a physical swatch book before print production.*

### Approved Surface Pairings
- **White / Paper / Field Aluminum:** `echo-*-color.svg` (Ink + Signal Orange) or `echo-*-black.svg` (one-colour Ink).
- **OLED Black / Dark UI (`#0B0C0F`–`#1C1C1E`):** `echo-*-dark.svg` (Paper + Signal Orange) or `echo-*-white.svg` (one-colour White).
- **Signal Orange (`#FF4A1C`) backgrounds:** Use one-colour **Ink** (`echo-*-black.svg`) or **White** (`echo-*-white.svg`) — never place the two-tone mark directly on orange.
- **Irradiation rule:** Dark-ground masters (`*-dark.svg`, `*-white.svg`) are optically thinned (~2.5%) so white forms on dark grounds match the perceived weight of ink on light grounds. Do not simply recolor the light master white.
- **Busy or photographic backgrounds:** Use the contained app-icon tile (`echo-app-icon-oled.svg` or `echo-app-icon-aluminum.svg`).

---

## 5. Typography

- **Logotype:** The lowercase `echo` wordmark is custom-constructed as pure geometric SVG paths (Swiss grotesque proportions, horizontal stroke thinning, custom `h` shoulder arch). Never retype it in a system font.
- **UI & Headlines (recommended companions):**
  - **Primary Sans:** *Inter* or *Geist* (SIL Open Font License — commercial & UI safe) · System fallback: `"Segoe UI", system-ui, sans-serif`.
  - **Technical / Monospace (shortcuts, config, specs):** *JetBrains Mono* or *IBM Plex Mono* (SIL OFL) · Fallback: `ui-monospace, Consolas, monospace`.

---

## 6. Don'ts

- Don't stretch, squash, or rotate the mark or lockups.
- Don't recolour the left chassis in Signal Orange (Signal Orange belongs strictly to the right action key or the approved mono variant).
- Don't add drop shadows, outer glows, gradients, or stroke outlines.
- Don't resize or reposition the symbol relative to the wordmark inside a lockup.
- Don't place the uncontained full-size mark below `28 px` (use `echo-symbol-small-*` at `16–24 px`).
- Don't use the light master recolored to white on dark grounds (use the irradiation-compensated `*-dark` / `*-white` files).

---

## 7. Handover & Production Notes

- **Audit results:** All 8 core master SVGs scored **100/100** in `svg_audit.py` (zero `<text>`, zero rasters/filters, clean `fill-rule="evenodd"` holes, exact integer/1-decimal geometry).
- **Open checks before public launch:**
  1. Run a trademark search (USPTO / EUIPO / local registry) and reverse image search on the final symbol.
  2. Proof Signal Orange (`#FF4A1C`) against a physical Pantone swatch before commercial printing.
  3. For vinyl cutters or embroidery machines that require single-contour boolean unions, expand/flatten paths in Inkscape or Illustrator if needed (all SVG paths are already closed filled shapes with zero strokes).
