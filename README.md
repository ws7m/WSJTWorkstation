# WSJTWorkstation

A single-window FT8/FT4 workstation in Rust, using the WSJT-X decoders.
See [PLAN.md](PLAN.md). The app makes FT8 and FT4 contacts, up to five at once,
and logs them. Transmitting is new: try it into a dummy load first.

## Layout

| Folder | Contents |
|---|---|
| `decoder/wsjtx` | Unmodified WSJT-X decoder sources |
| `decoder/helper` | Small program that runs them |
| `crates/app` | The application |
| `crates/qso` | Reads messages and decides what to send next |
| `crates/modem` | Runs the helper; turns messages into transmit audio |
| `crates/flex` | FlexRadio control and audio |
| `crates/logging` | ADIF, WSJT-X compatible UDP messages, PSK Reporter |

## Build (macOS)

Needs Rust, plus `brew install gcc cmake fftw boost`.

    cmake -S decoder -B decoder/build
    cmake --build decoder/build -j 8
    cargo test

## Run

Build `target/WSJTWorkstation.app`, which can be moved to Applications:

    ./build-app.sh

The first time it opens, allow it to find devices on the local network, or it cannot
reach the radio. macOS may ask again after a new build. To run without making an app:

    cargo run --release -p workstation

The app starts disconnected. Choose FlexRadio or Icom in Settings, save, and press Connect.
If the radio is lost, the app keeps trying to get it back until you press Disconnect, which
also stops transmitting at once. Changing the radio in Settings disconnects it.

Settings keeps both radios, so changing between them is one choice.

- **FlexRadio:** enter its IP address, or leave it blank to find the radio on the network.
- **Icom:** only on a Mac, so far. It works through the
  [SDR-Control](https://ham-radio-apps.com/sdr-control-for-icom/) program and its
  CommonRadioAudio driver. In SDR-Control:
  1. Open Tools → Common Radio Interface, switch on a CAT server that claims to be an
     IC-7300, and let programs read, tune and transmit.
  2. Open Radio → Audio Streaming. Turn on RX streaming to a device such as
     CommonRadioAudio Out 1, and TX streaming from one such as CommonRadioAudio In 1.

  In Settings here, enter SDR-Control's address (127.0.0.1 on the same computer), the
  port of its CAT server, and the CI-V address. If that address is wrong, the app tries to
  find the right one and shows it. For receive audio choose the "Out" device, and for transmit audio an
  "In" device such as CommonRadioAudio In 1. The Power slider sets the radio's RF power.
  SDR-Control does not pass on power and SWR readings, so the app shows neither, and does
  not stop on high SWR. Set the radio's own transmit time limit as a last resort, since
  the app cannot unkey the radio if SDR-Control itself fails. macOS asks to allow the microphone, which
  is how it treats all arriving sound. It may ask again after a new build.

If a Flex program such as SmartSDR or AetherSDR is open, the app uses the slice that
has a DAX channel. If none is open, it makes its own slice. Settings are kept in
`~/Library/Application Support/WSJT-Workstation/settings.txt`, and every contact in
`log.adi` and `log.sqlite` in the same folder. The app shows recent contacts from the
database. If it is missing, the app makes it again from `log.adi`.

- Stations calling CQ show their distance and true direction from your grid, as in
  `CQ W1AAT FN32    785.5 mi, 045 deg`. Both are between the middles of the grids.
  They are green unless the log shows them worked on the same band in the last 8 hours.
- Click a decode or the waterfall to receive there; right-click the waterfall to
  transmit there.
- Double-click each station you want to work, and the app works them together. Those
  that transmit in the other periods, or are busy, are called when it is possible.
- Or press Call CQ to work everyone who answers.
  Several are worked at once, each on the frequency where it called. Others wait in a
  queue, strongest first; when nobody is left the app calls CQ again, until you stop it.
  Stay at the radio: calling CQ has no time limit.
- **Auto work POTA** listens for stations sending `CQ POTA`, in both even and odd periods, and
  works those not worked on the band in the last 8 hours, strongest first. It works alone,
  with Auto answer, or while calling CQ, when it hears only the periods between your CQs and
  those who answer you come first. If a park answers someone else, the app waits and calls
  again when they finish. It also works everyone who calls you. Stations that do not reply
  are left alone for 5 minutes. Auto answer skips parks unless this is on. STOP TX, or changing band or mode, switches it
  off, and it is off when the app starts.
- Call CQ POTA is the same as Call CQ, but sends `CQ POTA`. Enter your park in Settings, and every
  contact is logged with it (`MY_SIG` and `MY_SIG_INFO`) until you clear it.
- **To upload an activation to POTA,** enter a new whole number as the POTA session ID in
  Settings before you start. It is kept with each contact in `log.sqlite`, while a park is
  entered. Export POTA then saves that session's contacts as an ADIF file. Session IDs are
  not in `log.adi`, so they are lost if `log.sqlite` is deleted.
- If a tuner or amplifier keeps the radio from transmitting, the app misses that turn and
  tries again at the next. It gives up after 10 turns, or after 3 transmissions in a row
  are prevented. When a fault switches transmitting off, the reason stays on the screen.
  `messages.txt`, beside the log, keeps these messages with their times.
- The waterfall stops while you transmit, apart from the line that starts each period.
- **Auto answer** works every station that calls you, and then every station calling CQ that
  was not worked on the band in the last 8 hours, strongest first, up to Stations at once.
  Stations that do not reply are left alone for 5 minutes. It changes between even and odd
  periods by itself, at once when nobody is left on one side, and about every 5 minutes when
  there are stations on both. Directed calls, such as CQ DX or CQ EU, are skipped;
  double-click to answer one. STOP TX, or changing band or mode, switches it off.
- **Stations at once** sets the most signals to send together. They share the power:
  each of two gets a quarter of what one signal would have, and each of three a ninth.
- **STOP TX or Esc stops transmitting at once.** Transmitting also stops when SWR
  stays above 3 and when the band or frequency changes. After calling a station from
  the list, it stops when the contact ends or after 6 unanswered calls.
- **Clear** above either list empties that list. Contacts in progress go on.
- To send contacts to a logging program such as MacLoggerDX, enter its address in
  Settings, or your network's broadcast address.
- A separate guard process stops the radio if the app crashes or freezes. It cannot
  help if the computer loses power or its network, so also set a transmit timeout
  in the radio.

## Checks

Compare decodes with a `jt9` built from WSJT-X (20 simulated recordings per mode):

    cargo run --release --example compare -- decoder/build/ws-decoder path/to/jt9 20

Decode live from a Flex slice that is tuned to FT8 and has a DAX channel. This never transmits:

    cargo run --release -p flex --example receive -- ft8 decoder/build/ws-decoder 4

If it finds no radio, allow your terminal app in System Settings > Privacy &
Security > Local Network, or put `FLEX_IP=<radio address>` before the command.

Check receiving with no other radio program open (makes a slice on 20 m):

    cargo run --release -p flex --example receive -- own-session

Send a made-up contact to a logger (use your network's broadcast address):

    cargo run -p logging --example send_test_qso -- 192.168.1.255

Check the transmit settings, without transmitting:

    cargo run --release -p flex --example transmit_test

**Transmits:** sends a 5-second test signal through DAX. Use a dummy load:

    cargo run --release -p flex --example transmit_test -- --dummy-load-connected

Make full contacts with a simulated radio and station (two minutes, nothing on the air):

    cargo test --release -p workstation -- --ignored

## License

GPLv3. The decoders are by Joe Taylor K1JT and the WSJT Development Team. This
project is not part of WSJT-X and is not endorsed by its developers.
