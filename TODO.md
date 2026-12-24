# To do

Local fork only. Nothing here goes upstream.

## Features for later

### Per-exe switch to a system-wide color profile (for SDR games)

Full-screen SDR games skip DWM, so the DWM patch does not reach them. Idea: a
list of exe names; while one of them runs, the tray app sets DWM and browsers
back to sRGB and turns on an "sRGB to gamma 2.2" MHC2 color profile for the HDR
display, and reverses this when the exe exits.

- First a manual test, before any code: install a ready-made profile
  (dylanraga's `win11hdr-srgb-to-gamma2.2-icm`) for the current SDR brightness,
  set the tray app to sRGB, start an SDR game full screen and check the
  shadows. If the game is not corrected, drop the idea.
- The profile and the DWM patch must never be active together (double
  correction).
- The profile is only right for one "SDR content brightness" value: generate it
  in the app and redo it when the slider moves.
- It replaces the display's current HDR profile while active. Carry over the
  values of a Windows HDR Calibration profile.
- Real HDR content is bent while the profile is on.
- Switch while the exe runs, not on foreground changes (each switch flashes).

### Other Chromium-based apps

- WebView2 apps (new Teams, new Outlook, Widgets): same engine as Edge,
  probably a small addition.
- Electron apps (VS Code, Discord): each bundles its own Chromium in its exe.
  Check per app whether the matcher finds the code.

## Open faults (from the audit, none blocking)

- After a failed switch from one gamma to another, color spaces still on the
  first gamma are not found again.
- Two instances of one browser share the HDR switch.
- A failed HDR query is not retried.
- The tray menu is rebuilt while it is open.
- Debug builds can crash on unaligned reads (`dxcontainer.rs:60, 72, 179, 206`).
- `-c` mode ignores the HDR state; `-i` changes 157 shaders; `--nits` goes
  stale when the SDR brightness slider moves.
- A few Edge test runs timed out before patching; cause unknown.

## Not tested

- On a real DWM: re-patch after `Stop-Process -Name dwm -Force`, `restore`
  while the tray app runs, exit from the menu.
- Brave and Vivaldi.
- Protected (DRM) video.
- Screenshots, screen sharing and capture of HDR browser windows.
- An SDR display next to an HDR one.
