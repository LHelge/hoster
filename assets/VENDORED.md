# Vendored assets

Third-party files embedded in the hoster binary (ADR-0021). Nothing is loaded from a CDN.
Upgrading one means replacing the file deliberately, updating this table and checking the
upstream changelog. The tests in `src/web/assets.rs` fail if a file no longer matches the
SHA-256 recorded here.

| File | Upstream | Version | SHA-256 of the file | License |
|---|---|---|---|---|
| `htmx.min.js` | npm `htmx.org`, `dist/htmx.min.js` | 4.0.1 | `a0abb04f2f45a1f89d1d4844023245537e5e6014c87b144553e0607b4cc32130` | 0BSD (`htmx.LICENSE`) |
| `hx-sse.min.js` | npm `htmx.org`, `dist/ext/hx-sse.min.js` (the SSE extension, registers as `sse`) | 4.0.1 | `18ef2761356ec1fe0bb6d92612315b37517a7c1e9856b661c5ae81fef239d103` | 0BSD (`htmx.LICENSE`) |
| `jetbrains-mono-400.woff2` | GitHub `JetBrains/JetBrainsMono` release v2.304, `fonts/webfonts/JetBrainsMono-Regular.woff2`, Latin subset | 2.304 | `9498a2e109cae16f2dec519485504fc439ed7ae9ec36504ec0a53994df1fd968` | OFL-1.1 (`jetbrains-mono.LICENSE`) |
| `jetbrains-mono-500.woff2` | the same release, `JetBrainsMono-Medium.woff2`, Latin subset | 2.304 | `17b79a17c3dc15a643f8f931853a69b1b0d4b5dea3d3a775aa907e2b9f990a25` | OFL-1.1 (`jetbrains-mono.LICENSE`) |
| `jetbrains-mono-600.woff2` | the same release, `JetBrainsMono-SemiBold.woff2`, Latin subset | 2.304 | `5f07c783517142d9243f3c110be369c7c048336e93c76a4f2afe039284dc6dea` | OFL-1.1 (`jetbrains-mono.LICENSE`) |
| `xterm.js` | npm `@xterm/xterm`, `lib/xterm.js` (UMD build) | 6.0.0 | `14903579ff54664cd72f8e8699e6961a6272c21863ec1c3b118cdc8af5d4a972` | MIT (`xterm.LICENSE`) |
| `xterm.css` | npm `@xterm/xterm`, `css/xterm.css` | 6.0.0 | `854a7c0fb70e8b1a083c16797ab827299fb18744f5ad34f227b48337e33293c6` | MIT (`xterm.LICENSE`) |
| `xterm-addon-fit.js` | npm `@xterm/addon-fit`, `lib/addon-fit.js` (UMD build) | 0.11.0 | `ba3ea256ce0620a0992a197d6c9baea64823fc93d8da07a9e366ca9943c18527` | MIT (`xterm-addon-fit.LICENSE`) |
| `xterm-addon-webgl.js` | npm `@xterm/addon-webgl`, `lib/addon-webgl.js` (UMD build) | 0.19.0 | `b85f8d4b3e9756bebb757e3fe47134d70f03ea3d6b187624426d2e2b65dec06c` | MIT (`xterm-addon-webgl.LICENSE`) |

## Provenance

- Tarball: `https://registry.npmjs.org/htmx.org/-/htmx.org-4.0.1.tgz`
- npm integrity of the tarball (verified on download):
  `sha512-oF7JgXhDW9UXCy/k1ZYFUQgzu/rm19ORWPSPNL91vPluB2PB9+MV55tyQdH/w7o2EAbTYUG5SDW1R60mdkdqGg==`
- Downloaded 2026-11-07; `hx-sse.min.js` taken from the same tarball (integrity re-verified)
  on 2026-11-08.

## xterm.js

The terminal page's emulator (ADR-0076 §9): xterm.js 6 with its fit and WebGL addons, the
packages' prebuilt UMD files copied unmodified (the addons renamed with an `xterm-` prefix),
served as hashed assets and loaded only on the terminal page. Each ends in a `sourceMappingURL`
comment for a `.map` file that is not vendored; browsers ask for it only with DevTools open.

- Tarballs: `https://registry.npmjs.org/@xterm/xterm/-/xterm-6.0.0.tgz`,
  `https://registry.npmjs.org/@xterm/addon-fit/-/addon-fit-0.11.0.tgz` and
  `https://registry.npmjs.org/@xterm/addon-webgl/-/addon-webgl-0.19.0.tgz`, fetched with
  `npm pack` on 2026-12-18. npm integrity of the tarballs (verified, and the same as in
  `docs/spikes/xterm-csp.md`):
  - `@xterm/xterm` 6.0.0:
    `sha512-TQwDdQGtwwDt+2cgKDLn0IRaSxYu1tSUjgKarSDkUM0ZNiSRXFpjxEsvc/Zgc5kq5omJ+V0a8/kIM2WD3sMOYg==`
  - `@xterm/addon-fit` 0.11.0:
    `sha512-jYcgT6xtVYhnhgxh3QgYDnnNMYTcf8ElbxxFzX0IZo+vabQqSPAjC3c1wJrKB5E19VwQei89QCiZZP86DCPF7g==`
  - `@xterm/addon-webgl` 0.19.0:
    `sha512-b3fMOsyLVuCeNJWxolACEUED0vm7qC0cy4wRvf3oURSzDTYVQiGPhTnhWZwIHdvC48Y+oLhvYXnY4XDXPoJo6A==`
- Licence: MIT, each package's own `LICENSE` ("The xterm.js authors"), copied as
  `xterm.LICENSE`, `xterm-addon-fit.LICENSE` and `xterm-addon-webgl.LICENSE`.
- The terminal page alone is served with `style-src 'self' 'unsafe-inline'`: xterm.js's core
  injects a `<style>` element for its scrollbar, and its DOM renderer, the fallback without
  WebGL2, injects more and sets `style` attributes (ADR-0076 §9, `docs/spikes/xterm-csp.md`).
  The scripts need nothing else: no `eval`, no workers, no `blob:` URLs.
- Upgrading: fetch the new tarballs, check their integrity, replace the files and this table's
  rows, and run the terminal page in a browser with both renderers.

## JetBrains Mono

The admin UI's monospace face (ADR-0054), at weights 400, 500 and 600, served as hashed
`font/woff2` assets that `hoster.css` loads with `font-display: swap`.

- Archive: `https://github.com/JetBrains/JetBrainsMono/releases/download/v2.304/JetBrainsMono-2.304.zip`,
  SHA-256 `6f6376c6ed2960ea8a963cd7387ec9d76e3f629125bc33d1fdcd7eb7012f7bbf`, downloaded
  2026-11-08. The SHA-256 of the unsubset release files: Regular
  `a9cb1cd82332b23a47e3a1239d25d13c86d16c4220695e34b243effa999f45f2`, Medium
  `086c48dfbea9ddaff1320f7e09399b8e2924e88ce67453721255db3bdbb5a353`, SemiBold
  `918edad542a1da608fd2ba8daebaff9ac802309103fe760eed465b8b4e47faf1`.
- Subset with fonttools 4.68.0 (`pyftsubset`, with `brotli` for woff2), keeping every layout
  feature, to Google Fonts' "latin" range plus arrows and `≤ ≥`; text outside it falls back to
  the system monospace font:

  ```sh
  pyftsubset JetBrainsMono-Regular.woff2 --flavor=woff2 --layout-features='*' \
    --unicodes='U+0000-00FF,U+0131,U+0152-0153,U+02BB-02BC,U+02C6,U+02DA,U+02DC,U+0304,U+0308,U+0329,U+2000-206F,U+20AC,U+2122,U+2190-2199,U+2212,U+2215,U+2264-2265,U+FEFF,U+FFFD' \
    --output-file=jetbrains-mono-400.woff2
  ```

  and the same for Medium (500) and SemiBold (600).
- Licence: SIL Open Font License 1.1, the release's `OFL.txt`, copied as
  `jetbrains-mono.LICENSE`. The font declares no Reserved Font Name, so the subset keeps its
  name.

## Icons

The icon sprite (`/assets/icons.<hash>.svg`, ADR-0053) is generated at startup from
[Lucide](https://lucide.dev) glyphs in the `icondata` crate (`icondata_lu`, pinned in
`Cargo.lock`), so no SVG file is vendored here. Only the icons `src/web/icons.rs` names are
compiled in. Lucide is ISC-licensed, with the icons derived from Feather under MIT; both texts
are in `lucide.LICENSE`, and the sprite carries the copyright notice in a comment. Upgrading the
glyphs means `cargo update -p icondata_lu`; a glyph Lucide renamed fails the build, since
`icons.rs` names each one as a Rust item.

## CSP notes

The admin UI's CSP allows no inline scripts and no `eval` (`script-src 'self'`), so HTMX 4
features that compile attribute code into functions (`hx-on:*` handlers and similar) do not work
and must not be used. Use server-side logic and plain `hx-*` attributes instead.

`hoster.css` is hoster's own stylesheet, not vendored. `editor.js`, `copy.js` and `terminal.js`
are hoster's own scripts, not vendored either (ADR-0060). They follow the same rules: no inline
scripts, no `eval`, no `hx-on:*` and no `style=` attributes, with HTMX reached through
`addEventListener`.
