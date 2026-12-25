# Changelog

Notes shown in Zest's "What's new" window after an update. One `## vX.Y.Z` section per release, newest first: an optional one-line headline right under the version (Check for Updates shows only that line), then bullets under `###` headings: `### New` for new features, then one heading per feature area that changed (`### Game Cards`, `### Filters`, ...) with improvements and fixes together, and `### Other` for the odd ones. Reuse a heading's exact name from earlier releases.

## v2026.12.8
Ubisoft games without Ubisoft Connect, cloud saves, and EA App games that start and uninstall from Zest.

### New
- Linux: Ubisoft games can install, update and run without Ubisoft Connect, and their achievements count on your Ubisoft account. Sign in to your Ubisoft account in Game Sources, then turn on "Download games with Zest". Games with anti-cheat or Denuvo copy protection still need Ubisoft Connect.
- Linux and Mac: cloud saves for Epic and EA games you install without their launchers, and on Linux for Ubisoft games too. Newer saves are downloaded before the game starts, and yours are uploaded when you quit.
- If the saves on this PC and in the cloud have both changed, Zest asks which to keep. It keeps a copy of the ones that get replaced.
- Linux: EA achievements only count when you play through the EA App. This was already so for EA games Zest downloads, added in v2026.12.7. The first time you play one that has achievements, Zest asks whether to use the EA App. It remembers your answer for that game, and you can change it in the game's menu. Games without cloud saves do not share progress between the two ways of playing.
- Linux: Play now starts games in the EA App directly, without pressing Play there too.
- Linux: Uninstall Game removes a game the EA App installed, after asking you.
- Changelog in the menu's Help lists what changed in every version.
- Zest checks your store sign-ins once a day and renews the ones that can be renewed, so they last longer.
- Zest tells you when a store has signed you out, or is about to. Game Sources shows until when a sign-in lasts, if the store says so.

### Other stores
- Fixed stores set to sync when Zest starts waiting until you moved the mouse.
- Battle.net account: your IP address and account number no longer go into Zest's log, and Send Log removes them from older logs.
- Battle.net account: fixed showing as signed out after half an hour.
- PlayStation: Zest signs in again by itself instead of needing you every 10 days. For this it keeps your PlayStation sign-in code in your system's keyring; Disconnect deletes it. Sign in once more to switch this on.
- PlayStation: clearer sign-in steps.
- Mac: fixed Zest not being able to download Wine.

### Gamepad
- Fixed What's New not scrolling with a controller.

## v2026.12.7
Pick the DLC to install, Epic games without the launcher, and more reliable filters.

### New
- Linux and Mac: Epic games install without the Epic launcher by default.
- Linux and Mac: EA games can install and run without the EA App. Turn it on for the EA App in Game Sources. Games that need EA's anti-cheat won't work this way, and newer games with demanding graphics may not run on a Mac.
- Pick which of your DLC to install with Epic and EA games, or add more later from the game's menu. Works for games installed without the Epic launcher or EA App.
- Installs cut off by closing Zest continue where they stopped when you open it again.
- Choose which details List view shows, and in what order, under Settings > Appearance > List View Details. Tags and ProtonDB are new there.

### Game Cards
- Covers are sharper on Home, Library and Pick 6.

### Library
- List view gets wide art ready for the games on screen, so it shows sooner as you browse.
- Fixed List view not showing a new completion status when it changes.
- Fixed dates that could be a day off: they now follow your time zone everywhere, including filters, grouping by year, Playnite imports, CSV exports and the log.

### Filters
- Filters with more than one Game Title row now use every row.
- Fixed filters set to "is not", "excludes" or "does not contain" hiding games that have nothing in that field.
- Fixed Playtime filters missing games with no recorded playtime, and Last Played filters counting never-played games as played before any date.
- ProtonDB Confidence and art source filters list all their values.
- A tag you typed counts even if you didn't press Enter.
- Pick 6 and the Library now agree on custom SQL filters that divide numbers.

### EA App
- Fixed sign-in and store links, which broke when EA changed its website.
- Signing in now lasts 60 days instead of 4 hours, and renews itself as you use Zest.

### Other
- Downloads of 1 GB or more show their progress in GB.
- Windows: links that opened Documents open in your browser again. This fixes Sync SteamGifts Wins.

## v2026.12.6
A details page for List view, with wide art and full store descriptions.

### New
- List view shows the selected game on a details page: wide art, its facts and the full store description.
- Descriptions show the store's pictures and short clips.
- Change a game's wide art in the editor's new Wide tab.

### Library
- Games without an icon show their store's icon in List view.

### Filters
- Double-click a library button to show only that library; double-click again to show all.

### Steam
- Steam syncs no longer add tools, benchmarks, demos or betas after Steam's latest update.

### Other stores
- Blacklisting a game no longer hides a different game from another store.

## v2026.12.5
Faster starts, a simpler Settings window and UI tweaks.

### Speed and Memory
- Zest starts faster and uses less memory.

### Settings
- Settings is now one window, with its pages listed on the left.

### Home Shelves
- Shelves refill after an install, status change or launch.

### Filters
- Fixes for "Not set" and for filters on hidden platforms.

### Other stores
- SYNC ALL syncs Steam too.
- Blacklisted games no longer come back after a later sync.

### Imports
- Playnite import no longer has an undo; make a backup first.

### Other
- UI tweaks and small fixes throughout.

## v2026.12.4
Game trailers, sound effects, console themes and many fixes.

### New
- Watch Steam and some Epic trailers from a game's context menu.
- Optional sound effects under Settings > Sound, each replaceable.
- Nine console color themes.
- Themes can use your own video or picture as intro.
- Corner Rounding slider under Settings > Game Cards.

### Improvements
- Open Store Page works for more stores, searching when needed.
- Emulated and manually added games no longer offer store pages.
- Cards without outlines are now also rounded.
- Cards without outlines are now the same size as outlined cards.
- The intro and page drawing are faster on Macs.

### Fixes
- Switching between vertical and horizontal covers works again.
- Games showing the wrong game's artwork get their own again.
- Controller reaches more buttons; stray B menu opening fixed.
- Searches with no matches now say so.
- The Edit window's sync button no longer covers its title.

## v2026.12.3
Horizontal covers can fill their cards, plus card outline and tooltip fixes.

### New
- Horizontal covers can fill their cards, under Settings > Game Cards.

### Improvements
- Status outlines can be switched off and their colors reset.
- Click an outline rule's color to change it.
- New outline color NONE leaves matching cards bare.
- Card outlines' EDIT RULES button is now CONFIGURE.
- Tooltips opened by a click appear faster.

### Fixes
- Home's Recently Played shelves update on game launch.
- Click tooltips with a double-click action appear without moving the mouse.
- First switch to horizontal covers no longer freezes Zest.
- New libraries show the completion status outlines from the start.

## v2026.12.2
A startup intro, and a fix for blank sign-in windows on NVIDIA graphics under X11.

### New
- A startup intro with sound: the Zest logo forms out of thousands of points of light. It is off unless you switch it on, in this window or under Settings > Startup, where you can also play it or mute it. Any key, click or controller button skips it.

### Improvements
- Edit Home Page is in the main menu while you are on Home.
- Settings > Pages is now Settings > Startup, with the page Zest opens on and the intro.

### Fixes
- Store sign-in windows no longer stay blank on Linux with NVIDIA's graphics driver in an X11 session.

## v2026.12.1
Small fixes for card badges, full screen and Steam sign-in.

### Improvements
- Zest remembers full screen: close it while full screen and it opens full screen again. Leaving full screen still returns to your usual window size.
- The Installed badge comes with a green check, so it shows as soon as you pick it for a corner. Choose your own image under Settings > Game Cards, or Clear to go back to the check.

### Fixes
- Card badges: with the edit button turned off on every page, all four corners are free for badges again. The edit button's corner buttons are greyed out then.
- Steam sign-in now explains when an API key isn't available because the account has no Steam Guard Mobile Authenticator.

## v2026.11.2
Epic games without the Epic Games Launcher, plus fixes.

### New
- Epic Games: Zest can download, update and start Epic games itself, no Epic Games Launcher needed. Opt in under Game Sources > Stores > Epic Games. On a Mac, the game's Mac version is used when Epic has one; otherwise games run through Proton or Wine outside Windows. On Windows, Zest installs the Microsoft Visual C++ runtime and a game's listed prerequisites when needed (Windows asks for permission).

### Improvements
- A shorter menu. Stores, Emulators and Add Game are tabs of one Game Sources window, with Steam at the top of Stores. Duplicates, Blacklist & Junk Finder and HowLongToBeat Matches are under Library Tools.
- Duplicates: platform priority and hiding moved in from Settings, next to the suggestions.
- Settings regrouped: Game Cards (badges, outlines, tooltip, mouse actions), Pages (startup page, Edit Home Layout) and Updates are their own groups. Send Log to Developer is at the bottom of the list.

### Fixes
- Launch on a game to install while another job runs now waits its turn instead of doing nothing, and the same job is never queued twice.
- Epic Games sync: when Epic's store refuses Zest (it now does at times), the sync stops asking after a few tries and keeps the catalog's description instead of none. Plugins shows the games found so far, not "33 / 1".
- Horizontal Library: replaced cover art now shows on the cards (it stayed on the old picture).
- Card tooltip: the other-orientation cover shows again.
- Card tooltip: no longer appears on hover when a mouse action is set to show it.
- First start: a portable PlayDate next to the Zest folder is found for import.

## v2026.11.1
Welcome to Zest!

### What's changed
- The successor to PlayDate, rewritten from scratch in Rust as a native app, with no built-in browser.
- Copies your PlayDate library on first start.
- Backups are cross-compatible with PlayDate.

### Faster and lighter
- Starts quickly and switches pages instantly.
- Uses a fraction of the memory and almost no CPU when idle.
- Smooth scrolling through thousands of covers.
- Missing covers download first for the games on screen.
- No Python needed. Real Mac app for Intel and Apple Silicon.

### Steam
- Sign in with Steam fills in your SteamID and API key.
- The sign-in finds owned games the Web API misses.
- Real purchase dates without the Companion userscript.
- Sign-in kept in your system keyring.

### Other stores
- All fourteen stores built in: no plugins to install or update.
- Sign-in windows for most stores instead of pasting cookies.
- Purchase dates for GOG, Epic, EA, IndieGala and PlayStation read in the background.
- Install Humble, itch.io, IndieGala and GOG games from Zest.
- More Xodus Nexus sync options for Xbox.
- Windows: Uninstall Game runs the game's own uninstaller.
- Plugins can be written in any language.

### Home and Library
- Edit Home Page: a drag-and-drop map of your shelves.
- Cover Quality filter for low-res, misshapen or missing covers.
- Finds the same game listed under different editions (Deluxe, GOTY) so you can link them.
- Six new themes.

### Imports
- Playnite import adds statuses, categories as groups and missing games, with undo.

### Gamepad
- Most controllers work without setup on every system.
- Zest ignores the controller while you are in a game.

### Other
- Pick 6's Smart mode minimum review score is now a Tuning slider.
- Tutorial search understands other words for the same thing.
