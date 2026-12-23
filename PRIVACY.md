# Privacy

LumiBar has no account, no telemetry and no server of its own. Settings, notes, clipboard history, screen time and calendar entries stay on your PC, in `%APPDATA%\LumiBar`. Passwords and tokens are kept in Windows Credential Manager.

It connects to the internet only for these features:

| Feature | Connects to |
|---|---|
| Currency conversion in search | open.er-api.com |
| Morning news | thehindubusinessline.com, livemint.com, economictimes.indiatimes.com, or the sources you choose |
| Site logos in notifications and screen time | the site itself |
| Define (selected text) | dictionaryapi.dev |
| Search (selected text, or from search) | google.com, in your browser |
| Connected calendars | the calendar links you add |
| Creating Google Calendar meetings | Google, with your own key |
| WhatsApp in LumiBar (off until you turn it on) | WhatsApp Web |
| Wi-Fi sign-in | Microsoft's connection test page and your network's sign-in page |
| Phone Drop, presenter and phone remote | your phone, directly over your Wi-Fi |

Things worth knowing:

- **Name alert** uses Windows Live Captions, which run on your PC. Nothing is recorded. It is off until you set your name.
- **Phone remote, presenter and Phone Drop** use plain HTTP on your local network, protected by a random code in the link. Use them on a network you trust: on open Wi-Fi someone could read the traffic and take over the remote.
- **Debug logs** are written only if you turn them on (`LUMIBAR_DEBUG=1`). Read one before you share it.

**Text snippets, magic words and shortcuts** need LumiBar to see keys as you type them. It keeps the last 48 characters in memory to compare them with your own list. They are never written to disk or sent.

**Microsoft Store edition:** your data stays in the app's own folder, and Windows deletes it when you uninstall. Saved logins stay in Credential Manager until you remove them.

Otherwise, uninstalling keeps `%APPDATA%\LumiBar`. Delete that folder to remove your data. Saved logins are listed in Windows Credential Manager under names starting with `LumiBar/`.
