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

If a Flex program such as SmartSDR or AetherSDR is open, the app uses the slice that
has a DAX channel. If none is open, it makes its own slice. Settings are kept in
`~/Library/Application Support/Workstation/settings.txt`, and every contact in
`log.adi` in the same folder.

- Stations calling CQ show their distance and true direction from your grid, as in
  `CQ W1AAT FN32    785.5 mi, 045 deg`. Both are between the middles of the grids.
  They are green unless the log shows them worked on the same band in the last 8 hours.
- Click a decode or the waterfall to receive there; right-click the waterfall to
  transmit there.
- Double-click each station you want to work, and the app works them together. Those
  that transmit in the other periods, or are busy, are called when it is possible.
- Or press Call CQ to work everyone who answers.
  Several are worked at once, each on the frequency where it called. Others wait in a
  queue; when nobody is left the app calls CQ again, until you stop it.
  Stay at the radio: calling CQ has no time limit.
- **Stations at once** sets the most signals to send together. They share the power:
  each of two gets a quarter of what one signal would have, and each of three a ninth.
- **STOP TX or Esc stops transmitting at once.** Transmitting also stops when SWR
  stays above 3 and when the band or frequency changes. After calling a station from
  the list, it stops when the contact ends or after 6 unanswered calls.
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
