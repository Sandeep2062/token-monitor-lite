# Platform acceptance: manual checklist

What CI cannot prove, and what you must therefore confirm on real hardware.

The workflows in `.github/workflows/` run on GitHub-hosted `windows-2022` and
`macos-15`. They are real machines, so anything they cover is genuinely verified
and is recorded in `inventory.md` with its evidence. This file is the remainder:
behaviour that depends on a physical input device, a signed-in user session, a
human decision, or an OS surface the runner does not expose.

Every item below is **UNVERIFIED** until you do it. Nothing here is claimed.

---

## Windows 10/11, physical machine

### W1. Global shortcut (`RegisterHotKey`)

CI has no desktop to press a key on. The code path is compiled and its chord
parsing is unit-tested, but no key has ever been grabbed on Windows.

- [ ] Settings -> Window -> toggle shortcut, pick a chord, Save.
- [ ] Press it: the window shows/hides.
- [ ] Quit the app, relaunch, press it again: still works (the chord persisted).
- [ ] Hold the chord for 5 seconds: no repeated show/hide storm.
- [ ] Pick a chord another app already owns (e.g. `Win+E`). Expect a visible
      refusal notice in Settings, not a silent no-op and not a stolen hotkey.
- [ ] Clear the shortcut and Save: the key is released and hands control back to
      whatever owned it before.

### W2. Tray icon and close-to-tray

CI runs headless, so `tray_capable` is false there and close-to-tray is refused by
design. That refusal is tested; the working path is not.

- [ ] The tray icon appears after launch.
- [ ] Right-click: Open, Refresh now, Quit are all present and work.
- [ ] Settings -> Closing window -> "Hides to tray · Enabled", Save.
- [ ] Close the window (X): it disappears, the process stays, the tray icon
      remains. CPU in Task Manager is 0% and the window is not in the taskbar.
- [ ] Tray -> Open: the window returns with current data, not a stale frame.
- [ ] With close-to-tray on, tray -> Quit actually exits.
- [ ] Turn close-to-tray back off and confirm a close exits again.

### W3. Native notifications

- [ ] Enable a notification-worthy condition (for example a provider limit going
      critical) or trigger the app's own notification path.
- [ ] The toast appears in the Action Center.
- [ ] Focus Assist / Do Not Disturb suppresses it rather than the app crashing.
- [ ] Clicking the toast focuses the window.

### W4. Autostart (HKCU `Run` registry value)

CI cannot launch a new user session to observe startup.

- [ ] Settings -> Start at login, Save.
- [ ] Confirm `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` contains the
      entry, pointing at the installed path.
- [ ] Sign out and back in: the app starts, minimised, without a console window.
- [ ] Turn it off, sign out and in: the app does not start, and the value is gone.
- [ ] Move/rename the install directory with autostart on, then sign in: the
      failure is visible rather than silent.

### W5. Credential Manager in a real profile

CI proves a write/read/delete cycle in a throwaway runner profile. It does not
prove behaviour against a corporate profile with roaming/redirection.

- [ ] Settings -> Limits -> save a provider token.
- [ ] Open Windows Credential Manager: the entry exists under the expected target,
      and the secret is not readable as plaintext from the UI.
- [ ] Relaunch: the field shows "configured" without re-entering the token.
- [ ] Clear it: the Credential Manager entry is gone.
- [ ] On a domain-joined machine with a redirected profile, save and relaunch.
      A failure here should surface as "unavailable", never as a plaintext
      fallback. Verify no file under `%APPDATA%` contains the secret.

### W6. WSL scanning (running distros only)

The probe never starts a distro, and CI has no WSL. This is the one place a
mistake would be invisible until a user's laptop woke a stopped VM.

- [ ] With all distros stopped: launch the app. Source health shows no WSL
      sources, and `wsl.exe --list --running` is never triggered into starting one.
- [ ] Start one distro, refresh: only that distro's sources appear.
- [ ] Stop it again: its sources disappear rather than retaining stale rows.
- [ ] With two distros running, confirm Windows-host usage is not double-counted
      (the dedup is by device+inode; a WSL path and its `\\wsl$` equivalent must
      not both report the same session).
- [ ] Confirm no WSL distro was installed or started as a side effect of any of
      the above.

### W7. Installer in a non-admin user context

CI installs with `PrivilegesRequired=lowest` into `%TEMP%`. It does not test a
machine-wide install or an upgrade over a running instance.

- [ ] Install as a standard (non-admin) user to the default location.
- [ ] Install again over the top (same version): it upgrades without error and
      the app still starts.
- [ ] Install while the app is running: `CloseApplications=force` closes it, and
      the install completes.
- [ ] Uninstall from Settings -> Apps: the binary, shortcuts and
      `%LOCALAPPDATA%\token-monitor-lite` state are handled as documented.

---

## macOS, physical Apple Silicon machine

### M1. Keychain

CI's Keychain probe may report "unavailable" in a headless session, which is
recorded as skipped rather than passed. A real login session is required.

- [ ] Settings -> Limits -> save a provider token.
- [ ] Open Keychain Access: the item exists, kind and service as expected.
- [ ] Relaunch: the field shows "configured".
- [ ] Clear: the item is removed from Keychain Access.
- [ ] With Keychain locked (Keychain Access -> Lock): saving surfaces an error
      rather than hanging, and relaunching does not show a false "configured".

### M2. Bundle, ad-hoc signature and Gatekeeper

The bundle is ad-hoc signed and **not notarized by decision**. CI verifies it is
internally consistent; it cannot verify what Gatekeeper does to a *downloaded*
copy, because a locally built bundle is not quarantined.

- [ ] Download the release zip through a browser (so it gets the quarantine
      attribute), unzip, and double-click the app.
- [ ] Gatekeeper blocks it with the expected "unidentified developer" dialog.
      Right-click -> Open allows it after confirmation. Record the exact wording.
- [ ] `xattr -l "Token Monitor Lite.app"` shows `com.apple.quarantine` before the
      first launch and the expected state after.
- [ ] Launching from a path containing non-ASCII characters and from a path with
      a space works.
- [ ] The app appears in the Dock and the menu bar with the right name and icon.

### M3. Manual-replacement update flow

This is a product decision, not a bug: macOS verifies the archive digest and then
asks the user to replace the bundle. CI asserts the decision function returns
`Manual`; it cannot confirm the user experience.

- [ ] With a newer release published, the app reports an update is available.
- [ ] Clicking install downloads the zip, verifies its SHA-256, and reports a
      manual replacement rather than trying to overwrite the running bundle.
- [ ] The downloaded archive opens to a bundle; dragging it to Applications over
      the old copy prompts to replace.
- [ ] After replacing, relaunch shows the new version, and all settings and
      credentials survived.
- [ ] Corrupt the downloaded zip or its `.sha256` sidecar, then retry: the update
      is refused with a digest error and nothing is installed.

### M4. Autostart (LaunchAgent)

- [ ] Settings -> Start at login, Save.
- [ ] `~/Library/LaunchAgents/` contains the expected plist with the correct path.
- [ ] `launchctl list | grep token-monitor` shows it loaded.
- [ ] Log out and back in: the app starts.
- [ ] Turn it off: the plist is removed and it does not start.

### M5. Global shortcut (`RegisterEventHotKey`)

- [ ] Set a chord in Settings and press it: show/hide works.
- [ ] Relaunch: the chord still applies.
- [ ] Choose a chord taken by a system shortcut; expect a refusal notice.
- [ ] With the chord set, confirm no "accessibility" or "input monitoring"
      permission prompt is required (a prompt would mean the design changed).

### M6. Notifications (`UNUserNotificationCenter`)

- [ ] The first notification triggers the system permission prompt.
- [ ] Denying permission degrades visibly; it does not crash or silently stop.
- [ ] Allow, then trigger again: the banner/notification appears.
- [ ] Focus mode suppresses it.
- [ ] The app appears in System Settings -> Notifications with its own entry.

### M7. Multi-display and scale

The window policy restores position only if the display still exists; that logic
is unit-tested but the OS interaction is not.

- [ ] Move the window to a second display, quit, relaunch: it reopens there.
- [ ] Disconnect that display, relaunch: it recentres on the primary rather than
      opening offscreen.
- [ ] Change the display scale (More Space / Larger Text), relaunch: the window is
      readable, not clipped, and the scale clamp (0.7-1.6) is respected.
- [ ] Toggle Dark/Light: the palette follows without a restart.

### M8. Sleep/wake and idle behaviour

- [ ] With the window visible, sleep the machine for 10 minutes, wake it: the app
      recovers and data is current without a manual refresh.
- [ ] With the window hidden (tray/menu bar), sleep and wake: CPU returns to 0%.
- [ ] `Activity Monitor` -> Energy: with the window hidden for 10 minutes, the
      app's idle wakeups stay flat (compare against the measured Linux figure of
      one wakeup per 60 s).

---

## Both platforms: things no CI can assert

### B1. Data correctness against your real client stores

The acceptance fixture is synthetic by design. Real Claude/Codex/OpenCode/... trees
have shapes the fixture does not. Per-client gaps are listed in the `UNVERIFIED`
column of `inventory.md`; this item is the umbrella check.

- [ ] Launch against your real home directory.
- [ ] Source health marks every source Detected (no unexpected Missing).
- [ ] Spot-check one client: the session count and total for a day you can verify
      by hand match what the client itself reports.
- [ ] Confirm no source is double-counted (compare the All-Captured total against
      the sum of per-client detail for the same period).

### B2. Resource measurements under real load

CI measures idle cost on a fixture. It cannot measure a real 10,000-session tree.

- [ ] Note RSS before and after a full first scan of your real data.
- [ ] Confirm RSS is flat afterwards (no growth over 30 minutes idle).
- [ ] Confirm a large rescan does not block the UI thread.

### B3. Signing and distribution decisions

- [ ] Confirm you accept shipping an ad-hoc signed, unnotarized macOS build, and
      that the README/About says so plainly.
- [ ] Confirm the Windows installer's unsigned status is acceptable, or supply a
      signing certificate.

---

## Recording results

When you have run an item, record it in `docs/migration/inventory.md` with the
date, the machine, and the outcome, using the same `VERIFIED` / `UNVERIFIED`
labels the rest of the file uses. An item you did not run stays `UNVERIFIED`
regardless of how green CI is.
