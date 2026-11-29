## Near 2.0.0

**Your AirPods, with their full controls, on Windows.**

Near 2.0 is a new Near, rebuilt from the ground up. It talks to your AirPods the way an iPhone does, so the controls you are used to finally work on your PC, from a small window and the system tray.

### Control

- **Noise control:** Noise Cancellation, Transparency, Adaptive, and Off, from the tray, the window, or a hotkey.
- **Stem controls:** choose what a press and a hold do, and set keyboard shortcuts for noise modes and more.
- **Conversation Awareness:** your media gets quieter while you talk.
- **Hearing Aid, Media Assist, and heart rate** on the AirPods that offer them.

### Listen

- **Exact battery** for left, right, and case, to the percent, with charging indicators and a tray percentage.
- **A popup when you open the case** nearby, which fades away on its own and stays hidden during full-screen games, videos, and presentations.
- **Automatic pause** when you take an earbud out, and resume when you put it back.
- **Sound that follows you:** it moves to your AirPods when you put them in and back to your speakers when you take them out. SteelSeries Sonar and other mixers keep their routes.
- **Low latency** for games and video, and a **mixer** that plays other inputs and outputs through your AirPods.
- **Sound comes back on its own** when your AirPods reconnect silent after you walk out of range, or after you switch away from their mic.

### Talk

- **Your AirPods as a clear mic** in any app, including through SteelSeries Sonar.
- **Noise suppression modes** that keep your voice and drop the room. If a mode is too heavy for your PC, Near steps down to a lighter one by itself.

### Everyday

- **Connects for you** when you take an earbud out of the case near this PC, and never pulls your AirPods away from your phone afterwards.
- **More than one pair?** Near follows the one Windows plays on.
- **Low battery alerts**, also for Samsung Galaxy Buds and other Bluetooth headphones that report their battery.
- **54 languages**, light or dark, with your Windows accent color if you like.
- **Update notes:** Near tells you when a new version is out.

### Install

1. Install [usbip-win2](https://github.com/vadimgrn/usbip-win2/releases), then restart your PC if its installer asks.
2. Extract **Near-2.0.0-windows-x64.zip** to `C:\Program Files\Near`. The Near service runs from this folder, so keep it somewhere only administrators can change.
3. Open a terminal as administrator in that folder and run `.\NearService.exe --install`.
4. Pair your AirPods once in **Windows Bluetooth settings**, then run **Near.exe**.

**Coming from Near 1.x?** The new Near keeps your settings and its Start with Windows entry, and closes the old one when it starts. You can delete the old Near.exe afterwards.

**Updating later:** run `.\NearService.exe --stop` as administrator, quit Near, replace the files, and run `.\NearService.exe --install` again. **Removing Near:** run `.\NearService.exe --uninstall` as administrator and delete the folder; your Bluetooth adapter goes back to Windows' own driver.

### Compatibility

Windows 10 version 2004 or later, or Windows 11, x64, with a USB Bluetooth adapter (most built-in laptop Bluetooth is USB). Your other Bluetooth devices keep working as usual. Works with every AirPods, AirPods Pro, and AirPods Max model.

Near is free and open source under the GPL-3.0 license. No account, subscription, or telemetry; the only thing it asks the internet is whether a new version is out.
