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

- `-c` mode patches DWM, and restarts it for that, also when HDR is off.
  Skipping the patch then (commit `6229b3b` on branch `open-faults`) would
  leave people without it who turn HDR on later. Needs a decision.
- `--nits` goes stale when the SDR brightness slider moves. The README says how
  to refresh it by hand; doing it automatically restarts DWM after every move
  of the slider.
- A few Edge test runs timed out before patching; cause unknown.

## Not tested

- On a real desktop: the tray menu is now built when it is opened; a failed HDR
  query at startup is retried after 5 s.
- Two instances of one browser at once (unit tests only).
- Brave and Vivaldi.
- Protected (DRM) video.
- Screenshots, screen sharing and capture of HDR browser windows.
- An SDR display next to an HDR one.
