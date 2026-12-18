# Spike: vendored xterm.js under hoster's CSP

- Task: Bears `nqr.et`, for draft ADR-0076 §9 and OQ-48 (decision task `nqr.th`, epic `nqr`)
- Date: 2026-12-18
- Run on: Arch Linux, kernel 7.3.7, **Chromium 158.0.8127.107 headless** (`--headless=new`),
  WebGL through ANGLE on SwiftShader (software). Firefox and Safari are not installed here and
  were **not run**.
- Nothing was built or vendored. The npm tarballs and a throwaway page lived in a scratch
  directory, served by a small Python server that sends hoster's exact header (below).
- **Verdict: xterm.js 6.0.0 works under the unchanged CSP with the WebGL renderer
  (`@xterm/addon-webgl` 0.19.0), loaded before `term.open()`.** No `'unsafe-inline'` is needed.
  Two violations remain, both from one `<style>` element that xterm's core injects for its
  scrollbar thumb colours: they are logged as console errors at open and on each theme change,
  and the thumb is transparent unless hoster's own stylesheet supplies the colour, which works
  (verified). The **DOM renderer does not work** under the CSP (no colours, no cursor, collapsed
  spaces), and it is what xterm silently falls back to without WebGL2, so the terminal page must
  refuse to start rather than fall back. The canvas renderer no longer exists in xterm 6.
  The remaining choices are listed under [For the decision](#for-the-decision) and summarised in
  OQ-48.

## Results in short

| Setup | Renders correctly | Violations at load | Per theme change | Typing, then select, scroll and resize |
|---|---|---|---|---|
| 6.0.0, DOM renderer (default) | **No**: no ANSI colours, no cursor, leading spaces collapsed | 12 (`style-src-elem` and `style-src-attr`) | 10 | 4 on input, 2 after |
| 6.0.0, WebGL addon loaded after `open()` | Yes | 8 (6 from the DOM renderer that `open()` creates before the swap) | 2 | 0 |
| **6.0.0, WebGL addon loaded before `open()`** | **Yes** | **2** (scrollbar `<style>`) | **2** | **0** |
| 6.0.0, WebGL, before `open()`, browser without WebGL2 | **No**: silently the DOM renderer | 12 | 10 | 4 on input, 2 after |
| 5.5.0, DOM renderer | No, as 6.0.0 | 8 | 8 | 4 on input, 36 after |
| 5.5.0, canvas addon 0.7.0 after `open()` | Yes | 4 (from the DOM renderer before the swap) | 0 | 0 |

Counts are for one page load in the Mocha theme, read from a `securitypolicyviolation` listener;
the light-scheme runs gave the same counts. Every violation was also in Chromium's console as
`Applying inline style violates the following Content Security Policy directive 'style-src
'self''`. No `script-src`, `connect-src`, `img-src` or worker violation occurred in any run:
neither xterm.js nor its addons use `eval`, `new Function`, `blob:` URLs or workers.

## Versions tried

From `npm pack` of the public registry, integrity as npm reported it:

| Package | Version | Tarball integrity |
|---|---|---|
| `@xterm/xterm` | 6.0.0 (latest) | `sha512-TQwDdQGtwwDt+2cgKDLn0IRaSxYu1tSUjgKarSDkUM0ZNiSRXFpjxEsvc/Zgc5kq5omJ+V0a8/kIM2WD3sMOYg==` |
| `@xterm/addon-fit` | 0.11.0 (latest) | `sha512-jYcgT6xtVYhnhgxh3QgYDnnNMYTcf8ElbxxFzX0IZo+vabQqSPAjC3c1wJrKB5E19VwQei89QCiZZP86DCPF7g==` |
| `@xterm/addon-webgl` | 0.19.0 (latest) | `sha512-b3fMOsyLVuCeNJWxolACEUED0vm7qC0cy4wRvf3oURSzDTYVQiGPhTnhWZwIHdvC48Y+oLhvYXnY4XDXPoJo6A==` |
| `@xterm/addon-canvas` | 0.7.0 (latest, last published 2024-07; peer `@xterm/xterm ^5.0.0`) | `sha512-LF5LYcfvefJuJ7QotNRdRSPc9YASAVDeoT5uyXS/nZshZXjYplGXRECBGiznwvhNL2I8bq1Lf5MzRwstsYQ2Iw==` |
| `@xterm/xterm` | 5.5.0 (for the canvas addon only) | `sha512-hqJHYaQb5OptNunnyAnkHyM8aCjZ1MEIDTQu1iIbbTD/xops91NB5yq1ZK/dC2JDbVWtF23zUtl9JE2NqwT87A==` |

All four packages are MIT, each with its own `LICENSE` naming "The xterm.js authors". The
canvas addon has no 6.x release: xterm.js 6 dropped the canvas renderer, so the choice in 6 is
DOM or WebGL.

## How it was tested

- The page was served with exactly the `CSP` constant of `src/web/mod.rs`:

  ```text
  default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self';
  object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'
  ```

- Every script was a file from `'self'`: a probe loaded first that records each
  `securitypolicyviolation` event (directive, sample, source) and posts it back, the UMD builds
  from the tarballs (`lib/xterm.js`, `lib/addon-fit.js`, `lib/addon-webgl.js`,
  `lib/addon-canvas.js`), and a test script. The stylesheets were a copy of `assets/hoster.css`
  and the tarball's `css/xterm.css`, plus a page stylesheet sizing the container.
- Chromium was driven over the DevTools protocol (`Log` and `Runtime` domains captured, screenshot
  per page) with `prefers-color-scheme` emulated as dark and as light. Per page: open the
  terminal, `fit()`, write ANSI 16, 256 and 24-bit colours, bold, inverse and a psql-style table
  plus 60 lines of scrollback, set a new theme through `term.options.theme`, then type `ls`, Enter
  and Ctrl-C through real key events, wheel-scroll, drag-select, `selectAll()`, shrink the
  container through CSSOM and `fit()` again.
- **Control.** A page with an inline `<style>`, an inline `<script>`, a script-created `<style>`
  with text, an empty script-created `<style>` followed by `sheet.insertRule()`, a constructable
  stylesheet in `document.adoptedStyleSheets`, `setAttribute('style', …)` and `el.style.color =`.
  Chromium blocked the first four and the attribute, each with a violation; the empty `<style>`
  gets no `sheet` at all, so `insertRule` throws. The constructable stylesheet and the CSSOM
  property were applied with no violation. This confirms the header is enforced and tells which
  routes a patched file could take.
- Typed input arrived through `onData` as `"ls\r\u0003"` in every setup, and `selectAll()` gave
  the full 1232 characters, so input and selection work regardless of renderer.

## What xterm.js injects

Static reading of the tarballs' `src/` matches what the browser reported:

- **`src/browser/Viewport.ts`** (core, every renderer, new in 6): appends an empty `<style>` to
  `.xterm-screen` and sets its `textContent` to three rules for
  `.xterm .xterm-scrollable-element > .scrollbar > .slider` (normal, `:hover`, `.active`), taking
  the colours from the theme's `scrollbarSlider*Background`. It does this at open (two violations:
  the empty element, hash `sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=`, and the filled
  one) and again on every colour change. This is the only injection left with WebGL.
- **`src/browser/renderer/dom/DomRenderer.ts`**: two more `<style>` elements, one for the cell
  layout (`display: inline-block; height: 100%` on spans) and one of about 55 kB with the theme:
  foreground, cursor, selection and the classes `xterm-fg-0` … `xterm-bg-255`. Both are blocked,
  which is why the DOM renderer shows one colour, no cursor, and wrong cell geometry.
- **`src/browser/renderer/dom/DomRendererRowFactory.ts`** `_addStyle()`:
  `element.setAttribute('style', …)` for 24-bit colours and minimum-contrast adjustments. Blocked
  as `style-src-attr`.
- Both the core and the WebGL addon bundle VS Code's `dom.ts` (in the core's source,
  `src/vs/base/browser/dom.ts:971`), which has a `<style>`-creating helper. No violation in these
  runs was traced to it: none came from `addon-webgl.js`, and the core's were all the sites above.

Can options avoid them? **No.** `ITheme` and `ITerminalOptions` in 6.0.0 have nothing for a
nonce, a stylesheet or turning the injected styles off. What avoids the DOM renderer's two
elements is not creating that renderer: loading the WebGL addon before `term.open()` makes
`open()` start with WebGL (`WebglAddon.activate` defers itself to the core's `onWillOpen` when the terminal has no element yet), which removed 6 of the 8 load-time
violations. The Viewport element is created by the core in any case.

## The WebGL renderer, in detail

- Renders everything in the test correctly, judged from the screenshots: the 16-colour, 256-colour
  and 24-bit text, a 24-bit background, bold, inverse, the table's leading spaces, the cursor in
  the theme's colour, and the shrunken size after `fit()` (from 110×23 to 73×16).
- **The scrollbar thumb.** With the `<style>` blocked, its computed background is
  `rgba(0, 0, 0, 0)`: the scrollbar works but its thumb is invisible. With the three rules
  written in a `'self'` stylesheet (as `hoster.css` would carry them), the thumb got its colour
  (`rgba(147, 153, 178, 0.4)` in the test). The two console errors at open and per theme change
  stay. hoster's CSP has no `report-uri`, so they go nowhere but the console.
- **Without WebGL2** (Chromium with `--disable-3d-apis`): loading the addon raised nothing the page
  could see, and xterm quietly used the DOM renderer, broken as above. So `terminal.js` has to
  check for WebGL2 itself (`canvas.getContext('webgl2')`) before it opens a terminal, and handle
  the addon's `onContextLoss` (the addon's README answers it by disposing the addon, that is,
  falling back to the DOM renderer) by showing an error and closing instead. Context loss was not
  provoked in this spike.
- The WebGL here is software (SwiftShader). Behaviour on a GPU, in Firefox and in Safari was not
  observed.

## Theme from `hoster.css`

The test script read the custom properties with
`getComputedStyle(document.documentElement).getPropertyValue(…)` and passed them as
`new Terminal({ theme })`: `--inset` as background, `--text` as foreground, `--accent` as cursor,
`--hover` as selection, `--fail`, `--ok`, `--warn`, `--link`, `--accent` for red, green, yellow,
blue and magenta. Under the emulated dark scheme it got Mocha's values (`#11111b`, `#cdd6f4`,
`#cba6f7`, …), under light Latte's (`#ffffff`, `#4c4f69`, `#7420e3`, …), and the WebGL renderer
drew them. A later `term.options.theme = …` repainted with no violation from the renderer (only
the Viewport's two).

Two things for the terminal page, not tested further:

- `hoster.css` has no terminal palette. Its status colours are darkened for contrast on cards and
  there is no cyan, white, black or bright set, so the 16 ANSI colours need their own custom
  properties (Catppuccin publishes terminal palettes for Mocha and Latte) or constants in
  `terminal.js`. A scheme change at run time needs a `matchMedia('(prefers-color-scheme: dark)')`
  listener that sets the theme again.
- The test page did not serve hoster's JetBrains Mono files, so glyphs came from a fallback
  monospace font. The WebGL renderer draws glyphs into a texture atlas measured at open, so
  `terminal.js` should wait for `document.fonts.load()` of the face before `open()`.

## Sizes

hoster serves its assets uncompressed (`src/web/` and `src/proxy/` have no response compression),
so the raw size is what crosses the wire, once per version given the `immutable` hashed names.

| File | Raw | gzip -9 | brotli |
|---|---|---|---|
| `@xterm/xterm` 6.0.0 `lib/xterm.js` (UMD) | 488 663 | 120 455 | 99 311 |
| `@xterm/xterm` 6.0.0 `lib/xterm.mjs` (ES module) | 344 970 | 88 029 | 74 994 |
| `@xterm/xterm` 6.0.0 `css/xterm.css` | 7 112 | 2 512 | 1 941 |
| `@xterm/addon-fit` 0.11.0 `lib/addon-fit.js` | 1 521 | 657 | 543 |
| `@xterm/addon-webgl` 0.19.0 `lib/addon-webgl.js` (UMD) | 247 535 | 66 857 | 56 581 |
| `@xterm/addon-webgl` 0.19.0 `lib/addon-webgl.mjs` (ES module) | 126 558 | 35 765 | 31 384 |
| for comparison: `@xterm/xterm` 5.5.0 `lib/xterm.js` | 289 441 | 67 243 | 56 296 |
| for comparison: `@xterm/addon-canvas` 0.7.0 `lib/addon-canvas.js` | 94 607 | 23 240 | 20 074 |

The UMD set this spike ran (xterm, css, fit, webgl) is about 745 kB raw; the ES module builds
would be about 480 kB, loaded with `<script type="module">`, which `script-src 'self'` allows
(not run). For scale, `htmx.min.js` is about 37 kB. The UMD and ES files end in a
`sourceMappingURL` comment for a `.map` file that would not be vendored; the browser only asks
for it with DevTools open.

SHA-256 of the files as packed, for whoever vendors them:

```text
14903579ff54664cd72f8e8699e6961a6272c21863ec1c3b118cdc8af5d4a972  xterm/lib/xterm.js
b336ec65a086c056d4804b3d4c2347da5663d3f23c3f25be866467bd8857ad59  xterm/lib/xterm.mjs
854a7c0fb70e8b1a083c16797ab827299fb18744f5ad34f227b48337e33293c6  xterm/css/xterm.css
ba3ea256ce0620a0992a197d6c9baea64823fc93d8da07a9e366ca9943c18527  addon-fit/lib/addon-fit.js
b85f8d4b3e9756bebb757e3fe47134d70f03ea3d6b187624426d2e2b65dec06c  addon-webgl/lib/addon-webgl.js
5ac2cbbb8a861ba99176eda0ee91f10c08de32d091e3488edf699ad111131ebb  addon-webgl/lib/addon-webgl.mjs
```

## For the decision

These are inputs for `nqr.th`, not decisions:

- **The vendored set grows by one file.** Draft ADR-0076 §9 lists `lib/xterm.js`, `css/xterm.css`
  and `addon-fit`. Under the unchanged CSP the WebGL addon is required too, and WebGL2 becomes a
  requirement of the terminal page (a browser without it gets a message, not a terminal).
- **The two remaining console errors.** Options, for the owner:
  1. Accept them and put the slider rules in `hoster.css`. No relaxation, no patch; the cost is
     two CSP errors in the console per terminal open and per theme change. This is the smallest
     change and the one verified here.
  2. Patch the one `Viewport.ts` site in the vendored `xterm.js` to use a constructable stylesheet
     (`new CSSStyleSheet()`, `replaceSync`, `document.adoptedStyleSheets`), which the control page
     showed is allowed under the policy. Silent console, but a hand-edited vendored file whose
     SHA-256 no longer matches upstream, to be redone on every upgrade. Not tried on xterm itself.
  3. `style-src 'self' 'unsafe-inline'` on the terminal page only. Not needed for function with
     WebGL; it would only silence the errors, and would also make the DOM renderer usable as a
     fallback without WebGL2.
- **xterm 5.5 with the canvas renderer** also works (no violation after the swap) and is
  smaller, but it is the previous major line with no canvas addon for 6; not a basis for new
  code.

Not verified: Firefox, Safari, a hardware GPU, WebGL context loss, the ES module builds,
JetBrains Mono in the atlas, and the `nqr.5v` page itself (a real exec session behind it).
