# Windows HDR Gamma (`windows-hdr-gamma`)

Fixes washed-out SDR colors, lifted dark greys, and browser color shifts on **Windows 11 HDR** displays — **without disabling Multi-Plane Overlay (MPO)** and without altering real HDR games or videos.

When HDR is enabled in Windows 11, Desktop Window Manager (DWM) and Chromium browsers map SDR content to HDR using the **piecewise sRGB** transfer function instead of **power-law gamma 2.2**[<sup>1</sup>](https://github.com/dylanraga/win11hdr-srgb-to-gamma2.2-icm). Near-black shadow detail is lifted and midtones look chalky across the Windows UI, desktop apps, and web pages.

**Windows HDR Gamma** (`windows-hdr-gamma.exe`) is an extended fork of [`dwm_eotf_rs`](https://github.com/SERGEYDJUM/dwm_eotf_rs) (itself a Rust rewrite of [`dwm_eotf`](https://github.com/ledoge/dwm_eotf)[<sup>2</sup>](https://github.com/ledoge/dwm_eotf)) that fixes both **DWM** and **Chromium web browsers** in memory:

1. **Windows desktop & apps (DWM):** patches `dwmcore.dll`'s SDR-to-HDR shaders in memory to use gamma 2.2 (or any chosen exponent).
2. **Chromium web browsers (Edge, Chrome, Brave, Vivaldi):** patches each browser GPU process's sRGB curve *and* switches SDR pages onto the browser's own HDR presentation path in memory — so browsers stay at gamma 2.2 even on HDR/wide-gamut tabs, fullscreen video, and hardware overlays **with MPO left enabled**.
3. **Screen capture tools (`mdcap`):** publishes the active DWM curve in a volatile per-session registry record so HDR-aware capture tools encode SDR screenshots and recordings with the matching gamma instead of crushed shadows.

**Native HDR games and HDR videos are untouched.** No system DLLs or browser files on disk are ever modified, and no system-wide ICC/MHC2 profile bends real HDR output.

---

## What this does better than upstream `dwm_eotf_rs` (`master`)

| Area | Upstream `dwm_eotf_rs` (`master`) | Windows HDR Gamma (`windows-hdr-gamma`) |
|---|---|---|
| **Chromium browsers (Edge, Chrome, Brave, Vivaldi)** | Broken whenever a tab uses HDR/wide-gamut or MPO Independent Flip; requires disabling MPO globally (hurting game latency/efficiency) and still breaks on HDR-capable pages ([issue #8](https://github.com/SERGEYDJUM/dwm_eotf_rs/issues/8)). | Patches browser GPU processes in memory (curve replacement + always-HDR presentation). **MPO stays on**, no grey flash when overlays engage or leave, survives browser updates via machine-code analysis instead of fixed version offsets, supports multiple profiles/instances, and reports live status (`Edge`, `partly`, `failed`) in the tray menu. |
| **Tray app resilience & DWM restarts** | Any transient error exits the tray app; if DWM restarts (driver update, crash), the patch is silently lost until the next display change. | Supervisor watches the patched `dwm.exe` process handle and re-patches its successor automatically (with crash-loop protection after two rapid exits). Retries failed patches and failed startup HDR queries; surfaces errors in the tray icon and tooltip instead of exiting. |
| **Clean Exit & `restore` coordination** | Clicking **Exit** quits the process while leaving DWM patched; running `restore` while the tray app is open causes the tray app to re-patch DWM or lose track of state. | **Exit** cleanly removes the DWM patch and restores all patched browsers before closing, and guarantees the message loop exits (no zombie process). A per-session mutex prevents duplicate tray instances, and `windows-hdr-gamma restore` delegates to the running tray app when active. |
| **Multi-user & process safety** | Matches `dwm.exe` by name across all sessions; waits for DWM/`dwmcore.dll` without bounds; unaligned DXBC reads panic in debug builds; accepts `0`/`NaN`/`inf` CLI values. | Verifies `C:\Windows\System32\dwm.exe` in the caller's own Windows session only; identifies browser GPU processes by `(PID, creation time)` to prevent PID-reuse confusion; bounds all process, module, and window waits; uses `read_unaligned` for DXBC headers/digests; rejects invalid numeric CLI flags. |
| **Screenshots & SDR screen recording** | HDR floating-point screen captures assume sRGB, turning gamma-2.2 desktop shadows too dark. | Publishes a volatile per-session record under `HKLM\SOFTWARE\DwmEotfRsCaptureV1` (`PID`, creation `FILETIME`, gamma, brightness) and adopts inherited patches across restarts so tools like **[mdcap](https://github.com/Kaan88/mdcap)** match the active desktop curve automatically. |

---

## Quick Start

### 1. Install or build from source

**Installer (Recommended):** run `windows-hdr-gamma-Setup-<version>.exe` to install to `C:\Program Files\Windows HDR Gamma`, add a Start Menu shortcut, and optionally register the logon task. Upgrades cleanly stop and restart a running tray instance; uninstalling cleanly exits the tray app (restoring DWM and browsers) and removes the startup task.

To build the installer from source (requires Rust MSVC x64 and [Inno Setup 6](https://jrsoftware.org/isinfo.php)):

```powershell
.\scripts\build-installer.ps1
```

This writes `dist\windows-hdr-gamma-Setup-<version>.exe`, `dist\windows-hdr-gamma.exe`, and `dist\SHA256SUMS`.

**Portable binary only:**

```powershell
cargo build --release
```

Place `windows-hdr-gamma.exe` in a permanent folder. Running it requests Administrator privileges (required to read/patch `dwm.exe` in memory).

### 2a. Tray Mode (Recommended — required for Web Browser correction & HDR toggling)

Launch `windows-hdr-gamma.exe`. After the startup delay (`-w`, default 5 seconds), right-click the tray icon and check **Autostart** to register the logon task in Windows Task Scheduler.

Tray Mode:
- Automatically enables/disables the patch when you toggle Windows HDR (`Win + Alt + B`).
- Continuously patches newly launched or restarted Chromium browser GPU processes.
- Re-patches DWM automatically if `dwm.exe` restarts.
- Restores DWM and browsers cleanly when you click **Exit** or choose **sRGB (Disable)**.

|||
|---------------------|---------------------|
|![](.assets/on.png)|![](.assets/off.png)|

### 2b. Compatibility Mode (One-shot DWM patch only, no tray or browser watcher)

If you only want a one-shot DWM shader patch without keeping a tray process running (note: **does not** patch web browsers, since browsers spawn new GPU processes over time):

```powershell
.\windows-hdr-gamma.exe -c
.\windows-hdr-gamma.exe -c schedule
```

![](.assets/compat.png)

---

## CLI Reference

```text
Fixes washed-out SDR colors in Windows 11 HDR by patching DWM and Chromium browsers to gamma 2.2

Usage: windows-hdr-gamma.exe [OPTIONS] [GAMMA] [COMMAND]

Commands:
  dump        Dumps DWM's original shaders as DXBC
  restore     Restores original sRGB EOTF and enables Multi-Plane Overlay
  quit        Stops a running tray instance cleanly and restores DWM and browsers
  schedule    Creates a task ('windows-hdr-gamma') that runs the app on user logon
  unschedule  Removes the startup task from Task Scheduler
  help        Print this message or the help of the given subcommand(s)

Arguments:
  [GAMMA]  Exponent to use during EOTF patching [default: 2.2]

Options:
  -c, --compatibility-mode       Patch DWM and exit (disables tray mode)
  -m, --mpo-state <MPO_STATE>    Optional Multi-Plane Overlay toggle (set to false to prevent some apps from bypassing DWM) [possible values: true, false]
  -n, --nits <NITS>              Optional target SDR brightness in nits (depends on display setup, see ReadMe)
  -i, --ignore-whitelist         Patch every shader that contains sRGB EOTF or alpha correction patterns
  -s, --skip-patching            Prevent automatic patching on app start (tray mode only)
  -w, --wait-time <WAIT_TIME>    Delay (in seconds) before patching on start (tray mode only) [default: 5]
      --brightness <BRIGHTNESS>  Optional brightness multiplier (legacy dwm_eotf compatible factor)
      --no-alpha-fix             Disable alpha correction fix when increasing brightness (see ReadMe)
      --no-browsers              Leave web browsers alone, see ReadMe (tray mode only)
  -h, --help                     Print help
  -V, --version                  Print version
```

Most CLI options do not have separate tray controls, but Tray Mode honors them and preserves them when creating or updating the **Autostart** scheduled task (`\<PC_NAME>\<USER_NAME>\windows-hdr-gamma`). Registering or removing the startup task also cleans up any legacy `dwm_eotf_rs` task automatically.

---

## How Each Part Works

### Tray Mode & DWM Supervision
- Listens for `WM_DISPLAYCHANGE` to apply or remove the patch whenever HDR is turned on or off. If Windows cannot report HDR status during a display transition, the app retries every 5 seconds and waits for a valid reading before patching.
- Watches the patched `dwm.exe` process handle: if DWM crashes or restarts after a graphics driver update, the new DWM is patched automatically. If DWM exits repeatedly right after patching, supervision pauses after two rapid exits until you pick a mode in the menu.
- If a patch attempt fails, the app stays running, retries twice, switches the tray icon to **off**, and displays the failure reason in the tray tooltip.
- Running `windows-hdr-gamma restore` while Tray Mode is open hands the request to the tray instance, which switches to **sRGB (Disable)** and stays running.

### Web Browsers (Edge, Chrome, Brave, Vivaldi)
When a page uses HDR or wide-gamut elements, Chromium converts SDR content on the page to HDR itself using piecewise sRGB — bypassing DWM's SDR shaders completely and causing washed-out greys or visible shifts as overlays engage and disengage.

In Tray Mode, Windows HDR Gamma fixes supported Chromium browsers in two in-memory steps inside the browser's GPU process:
1. Replaces the sRGB transfer-function constants with your selected pure gamma (e.g. `2.2`), remembering the original curve cleanly across switches.
2. Redirects Chromium's output color-space helper so regular SDR pages also compose through the browser's HDR pipeline. Because the browser never hands raw SDR swapchains to Windows, pages look identical with **Multi-Plane Overlay enabled**, in windowed mode, and in fullscreen.

Notes on browser patching:
- **No disk modifications:** browser binaries on disk, native HDR video/canvas content, and non-sRGB color spaces are untouched. Original behavior is restored immediately when you select **sRGB (Disable)**, turn Windows HDR off, uncheck **Web Browsers** (`--no-browsers`), or click **Exit**.
- **Tray menu status:** opening the tray menu refreshes the active browser list (e.g. `Web Browsers (Edge)`).
  - `partly` — the gamma curve was patched, but always-HDR composition could not be enabled (SDR pages may still bypass DWM via MPO).
  - `failed` — a browser update changed machine code the analyzer relies on, or another tool (such as standalone Browser Gamma Fix) already modified that process; the browser is left untouched.
- **Multiple instances:** separate browser instances (e.g. distinct `--user-data-dir` profiles) are tracked independently and shown with their main PIDs when more than one runs.
- **Brightness flags:** `--nits` and `--brightness` apply only to DWM shaders; patched browsers follow Windows' **SDR content brightness** slider directly.
- **Mixed HDR + SDR multi-monitor setups:** if you drag a patched browser window onto a secondary *SDR* monitor while an HDR monitor is active, that window on the SDR monitor can appear slightly darker.
- **Video overlays:** H.264 SDR video in Edge matched surrounding page gamma in both windowed and fullscreen tests. Protected (DRM) video or hardware video overlays promoted separately by the browser may still bypass browser composition.
- **Diagnostic tool:** inspect compatibility or live running browser curves without changing anything:
  ```powershell
  cargo run --release -p browser_patcher --example browser_curve -- check "<path to msedge.dll or chrome.dll>"
  cargo run --release -p browser_patcher --example browser_curve -- status
  ```

### Multi-Plane Overlay (MPO)
Because Chromium browsers are fixed directly in their GPU process, **you can leave Multi-Plane Overlay ON** for lowest display latency and full gaming performance.

For non-browser apps that still use MPO Independent Flip:
- **Windows Terminal:** can briefly flash sRGB right after opening. Setting background opacity to **99%** (*Settings → Defaults → Appearance*) keeps it composed through DWM with MPO left on.
- Optional MPO registry toggle remains available via `-m false` / `-m true` or the **Multi-Plane Overlay** tray checkbox if you ever want it.

### Screenshots and SDR Screen Recordings (`mdcap` integration)
When DWM and browsers output gamma-2.2 linear values into Windows' HDR scRGB desktop buffer, screen-capture tools that assume sRGB encode dark tones too dark.

Windows HDR Gamma publishes a 20-byte volatile binary value per Windows session under `HKLM\SOFTWARE\DwmEotfRsCaptureV1` (`KEY_WOW64_64KEY`, value name `<session_id>`):
- `u32` DWM PID
- `u64` DWM process creation `FILETIME`
- `f32` active gamma exponent
- `f32` active DWM brightness factor (all little-endian)

**[mdcap](https://github.com/Kaan88/mdcap)** (v0.7.0+) verifies the live `dwm.exe` PID and creation time in the current session and automatically encodes floating-point HDR-desktop SDR screenshots and SDR display recordings with the published gamma — updating live during a recording if HDR or the patch is toggled. (Note: GDI-only scrolling captures cannot recover highlights above ~62% grey in HDR-patched browsers; use floating-point capture for browser screenshots.)

### Brightness Control (`--nits` / `--brightness`)
- `-n, --nits <NITS>` scales DWM's SDR paper-white target against the highest **SDR content brightness** slider value among active HDR displays, and patches `AlphaCorrectSDR` / `BoostSDRLuminance` shaders (unless `--no-alpha-fix` is passed) so translucent Windows UI surfaces stay balanced.
- Because the Windows slider is read at patch time, re-select your gamma in the tray menu (or re-run `-c`) after moving the Windows **SDR content brightness** slider to recalculate `--nits` (this restarts DWM once).
- `--brightness <FACTOR>` sets a raw legacy `dwm_eotf`-compatible multiplier directly.

### Shader Whitelist & Dumping
- By default, only a curated whitelist of DWM SDR shaders is patched (plus alpha/luminance shaders when brightness scaling is used).
- `-i, --ignore-whitelist` patches every shader in `dwmcore.dll` matching the sRGB pattern (157 shaders on one tested Windows 11 build; use with caution as non-whitelisted matches can affect other surfaces).
- `windows-hdr-gamma dump` exports DWM's DXBC shaders (30 top-level containers or hundreds of nested sub-shaders; pass `--big-shaders` for top-level only), suitable for inspection with 3Dmigoto's `cmd_Decompiler --disassemble-ms`.

---

## Known Limitations
- **Electron / NW.js / WebView2 apps** (VS Code, Discord, Teams, etc.) are not yet auto-patched by `browser_patcher` and may shift between sRGB and gamma 2.2 when MPO engages. Workaround: pass `--force-color-profile=scrgb-linear` / `hdr10`, or `--force-color-profile=srgb` with MPO disabled.
- **Fullscreen SDR games** that use Independent Flip bypass DWM regardless of MPO settings. Use [Special K HDR Retrofit](https://wiki.special-k.info/en/HDR/Retrofit)[<sup>3</sup>](https://wiki.special-k.info/en/HDR/Retrofit) or ReShade with Lilium's [SDR TRC Fix](https://github.com/EndlesslyFlowering/ReShade_HDR_shaders)[<sup>4</sup>](https://github.com/EndlesslyFlowering/ReShade_HDR_shaders) for fullscreen SDR games.

---

## Acknowledgements
- **[SERGEYDJUM/dwm_eotf_rs](https://github.com/SERGEYDJUM/dwm_eotf_rs)** — Sergey Dzhumageldiev's Rust DWM shader patcher and tray foundation on which this fork builds.
- **[ledoge/dwm_eotf](https://github.com/ledoge/dwm_eotf)** — original C DWM EOTF patcher concept.
- **[dylanraga/win11hdr-srgb-to-gamma2.2-icm](https://github.com/dylanraga/win11hdr-srgb-to-gamma2.2-icm)** — documentation and analysis of Windows 11's piecewise sRGB HDR issue.
- **[Browser Gamma Fix](https://github.com/mrsaliericz/browser-gamma-fix)** — method for locating Chromium's transfer curve and HDR output helper in memory (see [`browser_patcher/NOTICE`](browser_patcher/NOTICE)).
- **3Dmigoto** — DXBC shader disassembler/decompiler used for DWM shader research.
