# Brand assets

All artwork is hand-authored, animated SVG with no external fonts, images or network
dependencies. Animations use SMIL (no JavaScript), so they play anywhere the file is rendered
as an image, including GitHub READMEs.

## Core assets

| File | Size | Purpose |
| --- | --- | --- |
| `d-agent-banner.svg` | 1280×460 | dark-mode README hero |
| `d-agent-banner-light.svg` | 1280×460 | light-mode README hero (via `<picture>`) |
| `d-agent-logo.svg` | 512×512 | animated app icon / avatar |
| `d-agent-mono.svg` | 512×512 | flat single-color mark for constrained contexts |
| `social-preview.svg` | 1280×640 | repository social card source |
| `architecture.svg` | 1200×640 | animated architecture diagram |
| `learning-loop.svg` | 1000×620 | animated learning-loop diagram |
| `terminal-demo.svg` | 1000×540 | animated terminal session |
| `footer-wave.svg` | 1280×220 | animated footer |

## Gallery

Additional artwork generated in a 50-agent design sprint, kept for posts, release notes and
slides: `gallery/particle-network.svg`, `gallery/holographic.svg`, `gallery/starfield.svg`,
`gallery/speed-lines.svg`.

## Usage notes

- The palette is deep navy (`#04080f`–`#0a1c2b`) with cyan (`#35d6e8`), mint (`#8cf8e8`),
  blue (`#5b8cff`) and violet (`#6f5bff`) accents.
- Wordmarks fall back to DejaVu Sans, Inter or a generic sans; monospace copy falls back to
  DejaVu Sans Mono. Keep the dark background when placing the mark on light surfaces.
- The logo is part of the MIT-licensed repository. It is not a copy of Hermes Agent artwork.
