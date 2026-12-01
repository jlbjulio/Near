## Near 2.1.6

If you have Near 2.1.0 or later, Near offers this update itself. Click **Update now**.

### Fixed in 2.1.6

- AirPods could connect without sound when they and Near opened their Hands-Free channel at the same moment. Near now tries once more on the same connection. If they still stay silent, **Restart audio** in the tray menu remains available.

### New in 2.1.5

- If your connected AirPods go silent, right-click the Near tray icon and choose **Restart audio**. It restarts stereo Bluetooth audio while keeping Near's connection to the AirPods.

### Fixed in 2.1.4

- Near checks for a missing stereo output even if the AirPods were already connected at launch or took longer than usual to attach.
- When Near has switched to the speakers, it waits for the AirPods' output to become available before switching back.

### Fixed in 2.1.3

- Fixes blue screens (PFN_LIST_CORRUPT) that could hit while Bluetooth was in use, and more often when the PC was low on memory. Near now connects your adapter through usbip-win2 in a way that never leaves Windows' memory locked.

### Fixed in 2.1.2

- After an update, Near deletes the downloaded setup (about 70 MB) instead of keeping it.

### Fixed in 2.1.1

- The mic test no longer gets stuck when you close the window while it records, and it waits for your AirPods to switch back to stereo before playing your recording.
- Pressing the mic mute hotkey twice quickly now mutes and unmutes as expected.
- Near no longer unplugs USB devices that other apps share over usbip-win2.
- A connection that drops while Near is opening it is no longer shown as connected.
- If the uninstaller can't remove Near's service, Near keeps running normally so you can try again.
- When someone uninstalls Near with another account's administrator password, that account's settings are left alone.

### New in 2.1

- **One-click updates:** when a new version is out, Near downloads it, checks that it really comes from Near, and installs it. You only confirm the Windows prompt.
- **Windows notifications** for the things that need you, with buttons like Reconnect or Try again. The ones you missed while Near was hidden wait for you when you open it.
- **Mute your mic with a hotkey** (Win+Alt+M). Near shows when the mic is muted, even if you muted it somewhere else.
- **Mic test:** record five seconds and hear how you sound with your noise suppression mode.
- **Adaptive Audio level:** choose how much of the sound around you Adaptive lets through.
- **The noise mode in the tray tooltip.**

### Better in 2.1

- **Starts sooner after you sign in**, and Bluetooth is ready sooner after the PC boots.
- **A lighter default mic model** that keeps up on more PCs. Near times each model on your PC before using it, steps down when one is too heavy, and switches without a click in your voice.
- **Sound comes back on its own** in more cases: after the Windows audio service restarts, and when your AirPods' stereo output goes missing.
- **Quieter on battery:** Near no longer keeps Windows' timer at full speed while it waits.
- **Disconnect acts on the pair you chose**, also when you have more than one.
- **The keep-alive for low latency** now plays only on your AirPods, never on your speakers.
- **Closes cleanly** when you sign out, shut down, or update, and gives your volume back.
- **Easier with a screen reader and the keyboard:** Narrator reads Near's popups, and high contrast and "Always show scrollbars" are respected.

### Safer in 2.1

- Near never sends your Bluetooth chip vendor commands that could change it.
- Uninstalling stops before removing anything if Windows' Bluetooth driver can't come back, so you always keep a working adapter. It also asks whether to keep your settings.
- The setup checks for the WebView2 runtime and the USB drivers before it touches anything, and puts Windows' Bluetooth back if the install fails.
- Logs no longer keep pairing details.

### Install

1. Download **Near-2.1.6-setup.exe** and run it. It installs Near, its Bluetooth service, and the usbip-win2 USB drivers it needs.
2. Pair your AirPods once in **Windows Bluetooth settings**, then open Near from the Start menu.

**Coming from Near 2.0?** Run the new setup; it keeps your settings. From now on Near updates itself.

**Removing Near:** uninstall it from **Settings > Apps**; your Bluetooth adapter goes back to Windows' own driver.

**Prefer the ZIP?** Install [usbip-win2](https://github.com/vadimgrn/usbip-win2/releases), extract **Near-2.1.6-windows-x64.zip** to `C:\Program Files\Near`, and run `.\NearService.exe --install` there as administrator. The service runs from that folder, so keep it somewhere only administrators can change.

### Compatibility

Windows 10 version 2004 or later, or Windows 11, x64, with a USB Bluetooth adapter (most built-in laptop Bluetooth is USB). Your other Bluetooth devices keep working as usual. Works with every AirPods, AirPods Pro, and AirPods Max model.

Near is free and open source under the GPL-3.0 license. No account, subscription, or telemetry; it only asks the internet whether a new version is out, and downloads it when you choose to update.
