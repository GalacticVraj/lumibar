# Publishing on the Microsoft Store

The Store edition is the same exe. When Windows says it runs as a Store app (`install::store()`), it:

- asks on first run before hiding the taskbar, replacing Alt+Tab, Task View and Print Screen, and starting at sign-in
- leaves out Tune-up, replacing File Explorer, and the dark/light mode commands (they change Windows' registry)
- uses Windows' own startup switch, and keeps its data in its own folder, which Windows removes on uninstall

See it from an ordinary build with `LUMIBAR_STORE=1`.

## Steps

1. **Account.** Sign up at [Microsoft's Store page](https://developer.microsoft.com/en-us/store/register) as an *individual*. You need a personal Microsoft account, a government ID and a selfie.
2. **Name.** In Partner Center, choose *Apps and games > New product > MSIX or PWA app* and reserve `LumiBar`. If it's taken, reserve another name, and change both `DisplayName`s in `store/AppxManifest.xml` to match it.
3. **Identity.** Open *Product management > Product identity* and copy the three values into `store/identity.json`. They aren't secret.
4. **Build.** `.\build.ps1 store` makes `dist\LumiBar-<version>.msix`. It doesn't need signing: the Store signs it.
5. **Submission.** Fill in the pages below, upload the `.msix` under *Packages* and submit.
6. **Friends first.** Under *Pricing and availability*, choose **Private audience** and add your friends' Microsoft account emails. Only they can see and install it. You can go public later, but you can't go from public back to private.

Every update needs a higher `version` in `Cargo.toml`.

## What to enter

| Page | Entry |
|---|---|
| Category | Productivity (or Personalization) |
| Price | Free |
| Privacy policy | `https://github.com/GalacticVraj/lumibar/blob/main/PRIVACY.md` |
| Website | `https://github.com/GalacticVraj/lumibar` |
| Support | `https://github.com/GalacticVraj/lumibar/issues` |
| Accesses personal information | Yes |
| Age rating | Answer the questionnaire truthfully: no violence, gambling or user-to-user content |
| Screenshots | `docs/store/settings-*.png` and `docs/media/files.png`. Add one of your own desktop with the dock showing, with nothing private on screen |

### Description

> LumiBar is a dock and dynamic island for Windows 11. Open apps from a frosted-glass dock, see what's playing, your next meeting and your notifications in the island, and press Win + Space to find apps, files and quick answers.
>
> - Dock with live previews and magnification
> - Island for music, meetings, timers and notifications
> - Quick search for apps, files, sums, units and commands
> - Clipboard history, text snippets and copy text from the screen
> - Eye breaks, screen time and battery care
> - Lumi Files, a fast file manager (search for "Lumi Files")
> - Five themes, any accent color, and a switch for every feature
>
> LumiBar asks before it hides the taskbar. Quit it and Windows is exactly as it was. No account, no ads, no telemetry.
>
> LumiBar isn't affiliated with Microsoft, Google, WhatsApp or Anthropic. WhatsApp and web features need the Microsoft Edge WebView2 Runtime, which is part of Windows 11.

### Why it needs runFullTrust

> LumiBar is a Win32 desktop app. It draws a dock, lists and previews open windows, and handles global keyboard shortcuts, which need full trust.

### Notes for certification

> No login is needed. On first run LumiBar asks two questions: whether to use it in place of the taskbar, and whether to start at sign-in. Choosing No to the first leaves Windows unchanged.
> Press Win + Space for search, and type "LumiBar settings" to open its settings. To quit, use LumiBar settings > System > Quit LumiBar; the taskbar comes back.
> The keyboard hook handles LumiBar's shortcuts and the user's own text snippets. It keeps the last 48 characters in memory to match those snippets; nothing typed is written to disk or sent.
> Optional features that need the user's own accounts (calendar links, WhatsApp Web, Google Calendar) are off until set up.

## What could be refused

[Policy 10.2.8](https://learn.microsoft.com/en-us/windows/apps/publish/store-policies) allows changes to the Windows experience only with consent and by supported methods. Hiding the taskbar is asked for first, but Windows has no official way to replace it, so a reviewer may still object. If they do, ask which feature it was: Alt+Tab, Task View, Print Screen and the taskbar each have their own switch and can be left out of this edition.
