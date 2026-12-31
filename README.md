# WSJTWorkstation

A single-window FT8/FT4 workstation in Rust, using the WSJT-X decoders.
See [PLAN.md](PLAN.md). The app receives and decodes FT8 and FT4; it does not
transmit yet.

## Layout

| Folder | Contents |
|---|---|
| `decoder/wsjtx` | Unmodified WSJT-X decoder sources |
| `decoder/helper` | Small program that runs them |
| `crates/app` | The application |
| `crates/modem` | Runs the helper; turns messages into transmit audio |
| `crates/flex` | FlexRadio control and audio |
| `crates/logging` | ADIF, WSJT-X compatible UDP messages, PSK Reporter |

## Build (macOS)

Needs Rust, plus `brew install gcc cmake fftw boost`.

    cmake -S decoder -B decoder/build
    cmake --build decoder/build -j 8
    cargo test

## Run

    cargo run --release -p workstation

If a Flex program such as SmartSDR or AetherSDR is open, the app uses the slice that
has a DAX channel. If none is open, it makes its own slice. Settings are kept in
`~/Library/Application Support/Workstation/settings.txt`.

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

## License

GPLv3. The decoders are by Joe Taylor K1JT and the WSJT Development Team. This
project is not part of WSJT-X and is not endorsed by its developers.
