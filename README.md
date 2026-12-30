# Ondar

A small radio player for the macOS menu bar. Click the icon, pick a country, pick a station, listen.

Ondar plays live internet radio from the community directory [radio-browser.info](https://www.radio-browser.info), which lists tens of thousands of stations. It has no account, no ads and no analytics.

This is a beta. It works, and it still has rough edges.

## What it does

- Stations by country, and a search across all of them
- Favourites and recently played stations
- The title of the current track, when the station sends one
- A map of the selected country that shows where its stations are
- The play/pause key and Control Centre
- Pauses when your headphones or speaker disconnect

## What you need

A Mac with Apple Silicon (M1 or later) and macOS 12 or newer. It has been tested on macOS 26 only; if you run an older version, a report either way helps. Intel Macs are not supported.

## Install

1. [Download Ondar](https://cdn.crabnebula.app/download/metambuy/ondar/latest/platform/dmg-aarch64).
2. Open the DMG and drag Ondar to Applications before you open it for the first time. Updates need it there.
3. Open Ondar. It has no window and no Dock icon: look for it in the menu bar, at the top right of the screen.

The app is signed and notarised by Apple, so macOS should not show a security warning. If it does, please report it.

To quit, right-click the icon in the menu bar and choose Quit Ondar. When there is a new version, a blue button appears at the bottom of the popover.

## Known limits

- Some stations will not play: HE-AAC v2 and Opus streams are not supported, and some stations in the directory are off air.
- Fewer than half of the stations in the directory give a location, so the map shows only part of them. The list has them all.
- There is no sleep timer, and the next and previous media keys do nothing.
- Right after you choose a country, typing in the search may do nothing. Close the popover and open it again. The cause is not known yet; if it happens to you, a report helps.

## Privacy

What leaves your Mac:

- **The stream you play.** The station's server sees your IP address, as with any player.
- **Requests to radio-browser.info** for the lists of countries and stations. The first search downloads the whole directory (about 80 MB), then at most once a week. What you type stays on your Mac. Each station you start sends one "click", which the directory asks apps to send so it can count plays.
- **An update check** when Ondar starts, and once a day while it runs, to cdn.crabnebula.app, which hosts the releases. It sends Ondar's version and your Mac's platform.

Ondar keeps a log on your Mac, in `~/Library/Logs/eu.ondar.radio/`. It lists the stations you played. It is never sent anywhere.

## Report a problem

[Open an issue](https://github.com/metambuy/ondar/issues) and say what you did, what you expected and what happened, with your macOS version and Ondar's version (right-click the icon, About). Issues are public, so read the log before you attach it.

## Build it yourself

Ondar is written in Rust with [Tauri](https://tauri.app) and a thin React view. See [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## Credits and licence

Station data: [radio-browser.info](https://www.radio-browser.info). Map: made with [Natural Earth](https://www.naturalearthdata.com). Audio: [rodio](https://github.com/RustAudio/rodio) and [Symphonia](https://github.com/pdeljanov/Symphonia).

Ondar is a project by Martín Vieira, built during an apprenticeship at [CrabNebula](https://crabnebula.dev). The code is under the [MIT licence](LICENSE). The licences of the software it includes are in the app, under About. *Ondar* is Basque for sand.
