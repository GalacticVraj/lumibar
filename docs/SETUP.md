# Setting up LumiBar

LumiBar works as soon as it is installed. Everything below is optional. The same steps are in the app: press **Win + Space** and type `guide`.

## 1. Your name

Open *LumiBar settings > Customize* and click **Change**, or press **Win + Space** and type one of these, then Enter:

| Type | What it does |
|---|---|
| `my name Priya` | Used in the greeting, on your birthday, and to notice when someone says your name on a call |
| `my birthday 21 july` | Balloons on the day |
| `my greeting Namaste` | Your own words, taking turns with "Good Morning" |

`my name none` clears it (the same works for the others).

## 2. Calendar

1. Open [Google Calendar settings](https://calendar.google.com/calendar/r/settings) on a computer.
2. Click your calendar under *Settings for my calendars*, then *Integrate calendar*.
3. Copy **Secret address in iCal format**. LumiBar offers to add it. If it doesn't, use *LumiBar settings > Calendar & calls > Paste link*.

Outlook and iCloud `.ics` links work too. Treat the link like a password: anyone who has it can read your calendar.

## 3. Create Google Meet meetings by typing

This makes `meeting today 5pm with Raj` in search create the event and copy its Meet link. Google requires a key for this. You make your own, free, once, in about 5 minutes. Never share the file or put it on GitHub.

1. Go to [console.cloud.google.com](https://console.cloud.google.com/) and create a project (any name).
2. Open [Google Calendar API](https://console.cloud.google.com/apis/library/calendar-json.googleapis.com) and click **Enable**.
3. Open [Google Auth Platform](https://console.cloud.google.com/auth/overview), click **Get started**, choose **External**, and fill in an app name and your email.
4. Under **Audience**, click **Publish app**. If you leave it in *Testing*, Google signs you out every 7 days.
5. Under **Clients**, choose **Create client**, type **Desktop app**, then **Download JSON**. Leave the file (`client_secret_….json`) in your Downloads folder.
6. Press **Win + Space**, type `meeting tomorrow 5pm test`, press Enter and sign in. Google says the app isn't verified. It is your own key, so choose *Advanced* and continue.

LumiBar moves the key into Windows Credential Manager. You can delete the downloaded file and the test meeting.

| Problem | Fix |
|---|---|
| "setup needed" | The file isn't in Downloads, or the client type isn't *Desktop app* |
| "turn on the Google Calendar API" | Step 2, in the same project as the key |
| Asked to sign in every week | Step 4 |

## 4. Campus, hostel or hotel Wi-Fi

For networks that show a sign-in page:

1. Connect to the Wi-Fi.
2. Open *LumiBar settings > Customize* and click **Save login** (or type `save wi-fi login` in search), and enter your user name and password.

LumiBar signs in by itself from then on. It asks before sending the login to a sign-in site it hasn't seen, because anyone can set up a Wi-Fi with the same name. Remove the login with *LumiBar settings > System > Wi-Fi sign-in > Forget*.

It supports UniBox, Sophos/Cyberoam, FortiGate and most simple login forms. Pages with a captcha or an SMS code need the browser.

## 5. Google password by fingerprint

1. Set up Windows Hello: *Windows Settings > Accounts > Sign-in options*.
2. Press **Win + Space**, type `change google login`, and enter the email and password.
3. On Google's sign-in page press **Win + Shift + P** and touch the reader.

It fills in one Google account, and only on `accounts.google.com`. It isn't a password manager. For other sites use your browser's, or one like [Bitwarden](https://bitwarden.com/).

## 6. WhatsApp

Turn on *LumiBar settings > Calendar & calls > WhatsApp in LumiBar*, press **Win + Shift + W**, and scan the QR code from your phone (*WhatsApp > Linked devices*). It uses about 200 MB of memory. It is WhatsApp Web in its own window, and LumiBar has no connection to WhatsApp or Meta.

## 7. Windows settings that help

- **Notifications in the island:** *Privacy & security > Notifications*, allow desktop apps to access notifications.
- **Three-finger swipes:** *Bluetooth & devices > Touchpad > Three-finger gestures*, set to **Nothing**.
- **Wi-Fi list:** *Privacy & security > Location*, on. Windows needs it to list networks.

## 8. Claude Code

To see progress and "Claude needs you" in the island, add this to `%USERPROFILE%\.claude\settings.json`. Replace `YOU` with your Windows user folder. If the file already has `hooks`, add these entries to it.

```json
{
  "hooks": {
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "\"C:/Users/YOU/AppData/Local/Programs/LumiBar/LumiBar.exe\" --claude UserPromptSubmit", "timeout": 5 }] }],
    "PreToolUse": [{ "matcher": "*", "hooks": [{ "type": "command", "command": "\"C:/Users/YOU/AppData/Local/Programs/LumiBar/LumiBar.exe\" --claude PreToolUse", "timeout": 5 }] }],
    "Notification": [{ "hooks": [{ "type": "command", "command": "\"C:/Users/YOU/AppData/Local/Programs/LumiBar/LumiBar.exe\" --claude Notification", "timeout": 5 }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "\"C:/Users/YOU/AppData/Local/Programs/LumiBar/LumiBar.exe\" --claude Stop", "timeout": 5 }] }],
    "SubagentStop": [{ "hooks": [{ "type": "command", "command": "\"C:/Users/YOU/AppData/Local/Programs/LumiBar/LumiBar.exe\" --claude SubagentStop", "timeout": 5 }] }],
    "SessionEnd": [{ "hooks": [{ "type": "command", "command": "\"C:/Users/YOU/AppData/Local/Programs/LumiBar/LumiBar.exe\" --claude SessionEnd", "timeout": 5 }] }]
  }
}
```

From the Microsoft Store, the path is `C:/Users/YOU/AppData/Local/Microsoft/WindowsApps/LumiBar.exe` instead.

Remove these entries if you uninstall LumiBar.

## 9. Make it yours

Everything here is per person: nothing about your name, networks or accounts is in the app itself.

**Settings.** Press **Win + Space** and type `lumibar settings`. Dock size, theme, shortcuts, reminders, battery limit and so on each have a switch. Every page works from the keyboard: Tab moves, Space or Enter presses, Left and Right move a slider. *Appearance > Advanced > Reset the look* undoes your styling.

**Modules.** *LumiBar settings > Customize > Modules* turns whole features off: music, clipboard history, notes, text from screen, phone tools, tiling, spotlight, meeting keys, Google login, charging animation and news. A module that is off never starts, and its shortcut goes back to Windows. Press *Restart now* to apply.

**Your lists.** Press **Win + Space**, type `customize`, and edit the file that opens. Save it and the change applies, without a restart.

| In the file | What it changes |
|---|---|
| `news` | The news tabs and their RSS feeds (up to 5 tabs, `https://` only). The first tab is the morning brief |
| `study_words` | Words in a window title that count as studying |
| `distractions` | Sites and apps hidden during a focus session (Obsidot's own list is used if you have it) |
| `share_network`, `share_map`, `share_marble` | Which meeting names get which screen-share wallpaper, and the line on it |

For example, to read world news instead:

```json
"news": [
  { "name": "World", "feeds": [{ "name": "BBC", "url": "https://feeds.bbci.co.uk/news/world/rss.xml" }] }
]
```

If the file has a mistake, LumiBar says where and keeps using the last good lists. Delete the file to get the built-in lists back.

**Screen-share pictures.** Put your own `share-base.jpg`, `share-base-map.jpg` or `share-base-network.jpg` in `%APPDATA%\LumiBar`.

**Text snippets.** *LumiBar settings*, search for *snippets*, then *Edit*.

**Another laptop.** LumiBar reads the screen size, scaling, battery, touchpad and taskbar pins from the PC it runs on. Without a battery, the charging features stay quiet; without a fingerprint reader, Windows Hello asks for your PIN or face.

## 10. If you'd rather keep Windows' own

| To get back | Turn off |
|---|---|
| The Windows taskbar | *LumiBar settings > Dock > Hide Windows taskbar* |
| File Explorer | *Productivity > Replace File Explorer* |
| Windows' Alt+Tab and Task View | *Multitasking > Replace Alt+Tab / Replace Task View* |

Quitting LumiBar puts all of them back.
