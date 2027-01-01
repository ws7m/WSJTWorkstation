# WSJTWorkstation: Analysis and Plan

Status, 2026-12-31: stage 1 is complete ([results](#stage-1-results)); a first version of stage 2 runs; stages 3 and 4 have made contacts on the air, and stage 5 works on the real radio.

Based on reading the WSJT-X 3.0.2 source (commit `967c85a61`) and its bundled user guide, the FlexRadio API wiki, the mfsk-core project pages, and FCC Part 97. Paths such as `lib/ft8/foxgen.f90` refer to the WSJT-X repository.

## Goal

**A workstation:** one program, in one window, for everything involved in FT8 and FT4 QSOs, without switching to other programs. Judge every feature against this.

It is a Rust application with the functionality of WSJT-X, reusing WSJT-X's own Fortran/C decoders, for the Flex 6600 first and Icom radios (IC-7300, IC-7110) later. Initial modes are FT8, FT4 and WSPR, with room to add others. macOS comes first; Windows and Linux are end goals. For personal use, possibly shared with friends, not widely published. Added features:

1. **Auto-CQ:** call CQ, work and log everyone who answers, then return to CQ.
2. **Filtering** of the received list: CQ, callsigns, POTA and similar.
3. **Logging** of each completed or manually logged QSO to an ADIF file and over UDP.
4. **Multiple stations at once:** answer, for example, three selected stations in each transmission.

## Outcome

Feasible. All four features can be done. Reuse the WSJT-X decoders unchanged and write everything else in Rust: this removes the largest technical risk, matching WSJT-X's weak-signal performance. Build in stages, starting with FT8/FT4 on the Flex 6600, then WSPR, rather than recreating all of WSJT-X before anything is usable.

## Languages: Rust application, WSJT-X decoders

### What is written in Rust

Everything except the signal decoders and message encoders: UI, waterfall, QSO engine, radio control, audio, logging and UDP. `widgets/mainwindow.cpp` is 17,433 lines mixing these together, so redesign it; do not translate it.

### What is reused from WSJT-X

- **FT8/FT4 decoding:** the Fortran routine `multimode_decoder` (`lib/decoder.f90`) and the code it calls.
- **WSPR decoding:** the `wsprd` program (`lib/wsprd`, mostly C with one Fortran decoder file).
- **Message encoding:** `genft8`, `genft4` and `genwspr`, which turn a message into tones. Rust turns the tones into audio, checked against WSJT-X's `gen_ft8wave` and `gen_ft4wave`.

Copy these sources into their own folder with their copyright notices, and record the WSJT-X commit they came from. Do not edit them, so later WSJT-X decoder improvements can be brought in.

### How they connect

WSJT-X already runs its decoders as separate programs (`jt9` and `wsprd`). We do the same:

- **FT8/FT4:** `jt9` cannot be used live as is, because its live mode receives audio through a Qt shared-memory class (`lib/shmem.cpp`). Write a small Fortran helper program that replaces only that layer: it reads audio and settings from standard input, calls `multimode_decoder`, and prints decodes. This avoids shipping Qt.
- **Keep the helper running** between periods. The decoder remembers earlier callsigns and decodes, which restarting would lose.
- **Match WSJT-X's timing:** it decodes FT8 in three passes, starting before the period ends. The helper must do the same to leave time to reply.
- **Encoding:** a second copy of the helper, so a transmit message never waits for a decode to finish.
- **WSPR:** run `wsprd` as is on each two-minute recording.
- **Not linked into the Rust program:** the Fortran uses global state, prints its results and can stop the whole process on an error. As a separate program, a crash loses one period and the app restarts it.

### Costs of this approach

- Building needs a Fortran compiler (gfortran) and the FFTW library, as well as Rust. Some of the C++ checksum code also needs Boost.
- Each platform's package must include the helper programs and their libraries. Windows is the most work.
- The decoders stay in Fortran, so changing decoder behavior means working in Fortran.

### Alternative kept open

[mfsk-core](https://github.com/jl1nie/mfsk-core) is an all-Rust decoder library (GPL-3.0-only) whose author claims FT8/FT4 sensitivity equal to WSJT-X. The claims are self-reported, it appears to have a single owner, and its API still changes. The common mode interface below lets it replace the Fortran later, one mode at a time, if it proves equal on our recordings or packaging becomes a burden.

### Adding modes later

Each mode is a self-contained module behind one common interface, which declares:

- its name, submodes and transmit/receive period (15 s FT8, 7.5 s FT4, 120 s WSPR);
- a decoder: audio for one period in, decoded messages out;
- an encoder: message in, transmit audio out;
- its operating style: two-way QSO (FT8, FT4) or beacon (WSPR).

The same WSJT-X routine also decodes FST4, Q65, JT65, JT9 and JT4, so adding those later is mostly settings, encoding and display work.

The clock, waterfall, radio, logging and UDP code must not contain mode-specific logic. FT4 and WSPR test this early, because they differ from FT8 in period and operating style.

## Features

### QSO engine (shared by features 1 and 4)

One engine tracks several contacts at once, each with its own state, retry count and audio offset. Auto-CQ is this engine with one transmit signal; multi-station operation is the same engine with more.

### 1. Auto-CQ

WSJT-X deliberately stops transmitting after a QSO, except in Fox mode (`cease_auto_Tx_after_QSO`).

- Callers enter a queue, which is worked until empty; then CQ resumes.
- Required: retry limits, duplicate checks, transmit watchdog, instant stop.

### 2. Filtering

- Filter by CQ, callsign, and text such as POTA. WSJT-X already has CQ-only, include/exclude words and continent filters.
- Filters affect display only, and the band list shows only what matches. Stations calling us always appear in the list on the right.

### 3. Logging

- Append each QSO to an ADIF file, and log it only once.
- Send the WSJT-X UDP messages "QSO Logged" (type 5) and "Logged ADIF" (type 12), as specified in `Network/NetworkMessage.hpp`, so existing loggers work.

**MacLoggerDX on another computer** (from its [WSJT-X help page](https://dogparksoftware.com/MacLoggerDX%20Help/mldxfc_wsjtx.html)):

- It uses UDP port 2237. For another Mac on the LAN, it says to send to the LAN broadcast address (`n.n.n.255`). It also supports a multicast group.
- Our app must therefore support broadcast, multicast and direct addresses, with address and port configurable.
- It logs type 5 by default. Its "WSJT-X Log ADIF" checkbox switches to type 12, which the page recommends for third-party FT8 programs. We send both; it uses whichever is selected.
- Also send heartbeat, status and decode messages, since it shows spots and the DX call.
- UDP gives no delivery confirmation, so the local ADIF file is the authoritative log, and the app needs a "resend QSO" action.

### 4. Multiple stations at once

One FT8 message cannot carry three full exchanges. Send separate FT8 signals side by side, as Fox mode does (`lib/ft8/foxgen.f90`: up to 5 signals, 60 Hz apart).

- **Power:** three equal signals at the same peak power get about 1/9 each (-9.5 dB), roughly 11 W each from 100 W.
- **Timing:** stations worked together must transmit in the same time slot. In a mixed selection, one slot's stations are worked first and the others wait.
- **Etiquette:** WSJT-X guidance keeps its multi-signal DXpedition mode out of the normal FT8 sub-bands. The operator asked for several (2026-12-31), so the default is three; the window has a control for it.

## Main window

Everything needed to operate is in one window. WSJT-X's separate waterfall window (Wide Graph) is not copied.

```
+--------------------------------------------------------------+
| Band/frequency | Mode | UTC and period timer | Radio status  |
+--------------------------------------------------------------+
| Waterfall: full width, short, always visible                 |
+--------------------------------+-----------------------------+
| Band activity                  | My QSOs                     |
| [CQ] [POTA] [filter text...]   | Active contacts and queue   |
| decoded stations               | messages to and from me     |
+--------------------------------+-----------------------------+
| Auto-CQ | Enable TX | Signals 1-3 | Log QSO | STOP TX        |
+--------------------------------------------------------------+
| Recent log entries             | Power, SWR, amp, tuner      |
+--------------------------------------------------------------+
```

- **Waterfall:** a small strip across the main window. Its height can be adjusted by dragging, but it cannot be closed or covered by other panels.
- **On the waterfall:** receive and transmit markers, including one for each signal when working several stations. Click to set the receive or transmit frequency, and label decoded callsigns where space allows.
- **Settings:** the only thing that opens separately, since it is not needed while operating.
- **STOP TX** is always visible.
- This layout is a starting point, to be adjusted once the receive-only version is usable.

## Rules and licensing

- **Unattended operation (assuming US operation):** with the operator at the controls, auto-CQ is local control. Unattended, [47 CFR 97.221](https://www.law.cornell.edu/cfr/text/47/97.221) limits automatic data stations to certain segments; outside them they may only answer, not call CQ. 14.074 MHz is outside them. Design for an operator present.
- **WSPR transmit:** WSPR is normally left running, so the same concern applies. [47 CFR 97.203](https://www.law.cornell.edu/cfr/text/47/97.203) allows automatically controlled beacons only in listed segments, the lowest being 28.20-28.30 MHz. Receive-only WSPR is unaffected. Default WSPR to receive only.
- **License:** the WSJT-X decoders are GPLv3, so the app that ships with them will be GPLv3 too. Private use is fine. Giving the app to friends counts as distribution, so they must be able to get the source under the same license; access to the repository is enough. It need not be published.
- **Name:** the WSJT-X `TRADEMARK.md` asks modified versions not to use "WSJT" in the name. The operator chose "WSJTWorkstation" for personal use (2026-12-31); it should change before copies are shared, since the policy covers distribution, not just public release.

## Flex 6600

- Connect directly over the network: commands on TCP 4992, audio as VITA-49 streams (`stream create type=dax_rx` / `type=dax_tx`).
- **Confirmed on the radio (receive):** discovery is on UDP 4992. DAX audio is 24 kHz stereo 32-bit floating point, 128 sample pairs per packet, sent from the radio's UDP port 4993.
- **Transmit settings belong to a session:** power and similar settings are only correct after joining the session of the program that owns the slice (`client bind`). Before that, the radio reports unrelated values.
- **Our own changes are not reported back:** the radio tells every other program about a change, but not the one that made it. Record each accepted change ourselves.
- **Transmit audio must be selected:** each program has its own DAX transmit stream, and the radio only uses the one selected with `stream set <id> tx=1`. A new stream starts unselected.
- **Confirmed on the radio (transmit):** audio goes to UDP port 4991 in the same packet format.
- **Fallback:** Flex's DAX virtual audio plus CAT.
- **Without SmartSDR open:** the workstation goal means the app should be able to set up and run the radio by itself. Confirm this in stage 1, along with sharing the radio when SmartSDR is open.

## Station control (later stage)

- **Radio power:** the Flex API sets transmit power and tune power (`transmit set rfpower=` and `tunepower=`, each 0-100) and can store them per band.
- **PGXL amplifier:** operate/standby through the Flex API (`amplifier set <handle> operate=0|1`), or directly over the network on TCP port 9008.
- **TGXL tuner:** directly over the network on TCP port 9010. Third-party projects use commands for autotune, bypass, operate and antenna selection.
- **Starting point:** the owner's own [Genius Control](https://github.com/ws7m/pgxl_tgxl_utility) already controls the TGXL, PGXL and Flex, and documents the ports, commands and quirks. Port its protocol code to Rust.
- **Home and away:** amp and tuner are optional devices tied to a station profile, such as "Home" or "Portable". Each profile also holds its own radio, grid locator, power limits and UDP address, since away from home a different radio is used on site. When the amp or tuner is not reachable, its panel is hidden and everything else works normally.
- **No remote operation:** the home radio, amp and tuner are controlled only from the home network.
- **No internet needed:** decoding, QSOs and logging must all work offline. QSOs can be sent to MacLoggerDX later with "resend QSO".
- **Clock check:** FT8 needs an accurate computer clock, which may drift without internet. Show a warning when decoded signals suggest the clock is off.

Safety rules:

- Tuning transmits a carrier, so it happens only when the operator asks, and never during a QSO.
- Stop transmitting, including auto-CQ, on an amp or tuner fault or high SWR.
- If the connection to the amp or tuner is lost during use, stop auto-CQ and alert the operator.
- Limit drive power separately for amp in operate and amp in standby.
- Check that multi-station signals stay clean through the amp as well as from the radio.

## Icom

- Target the IC-7300 and the new IC-7110, which the owner expects to operate much like the IC-7300MK2.
- No published IC-7110 specifications were found, so confirm its CI-V address, commands and audio connection when documentation is available.
- Baseline: CI-V control and USB audio, which the IC-7300 family provides. The [IC-7300MK2](https://www.icomamerica.com/lineup/products/IC-7300MK2/) also has a LAN port; consider network operation later.
- Keep per-model details, such as the CI-V address, in data rather than code.

Decided by the operator (2027-01-01): reach the Icom through the SDR-Control program, for both control and audio.

- **Control:** CI-V over TCP, to the "CAT" server in SDR-Control's Common Radio Interface, which claims to be an IC-7300. Frequency, mode, power, and transmit/receive can be read and set (`crates/icom`). The operator does not want Hamlib.
- **Other ways considered:** the Common Radio Interface's own protocol (port 40100) is not published yet; its specification is being written. TCI (port 40001 in the manual's example) is public, and carries control and both audio directions in one connection, without sound devices. It is the best candidate if CI-V or the sound devices disappoint.
- **Audio:** the CommonRadioAudio driver's sound devices, through Core Audio (`crates/sound`), which needs no added library. Other systems need their own version of that.
- **Done:** receiving, waterfall, decoding, tuning and power, tested with a simulated Icom and on the operator's own radio. Transmitting the same way.
- **Found with the real program (2027-01-01):** it answers at any CI-V address, and gives frequency, mode, data mode, power and transmit state. It refuses the SWR and power meters (15 12 and 15 11), so there is no stop on high SWR. The operator accepts this and relies on the radio's protection.
- **Safety:** the guard process (`crates/guard`, shared with the Flex) unkeys the Icom over its own connection if the app crashes, freezes or is killed. If control is lost while transmitting, the app reconnects to unkey. Nothing can unkey the radio if SDR-Control itself fails, except the radio's transmit time limit.

## Connecting

Added at the operator's request (2027-01-01). The app starts disconnected, and the operator presses Connect. A lost radio is tried again until the operator disconnects. Nothing asked for while disconnected is done later. If the connection fails while transmitting, the app goes back to unkey the radio even after Disconnect.

## Design

- **Core:** separate Rust modules for decoding (which runs the WSJT-X helper programs), QSO engine, radio, logging and UDP, all testable without a radio.
- **Radio layer:** one common interface; Flex first, Icom later.
- **Station devices:** amplifier and tuner sit behind their own interface, separate from the radio, so any combination works.
- **Screen:** `egui`, keeping the project in one language and suiting a live waterfall.
- **Platforms:** develop and test on macOS, but use cross-platform libraries throughout and build automatically on Windows and Linux from the start, so porting problems show up early.
- **Settings:** callsign, grid, radio and UDP address are all configurable, with nothing specific to one station built in.

## Stages

1. **Prove the risky parts:**
   - Build the decoders on the Mac and write the helper. On the same recordings, it must give the same decodes as WSJT-X's `jt9`; check `wsprd` the same way.
   - Stream Flex audio both ways into a dummy load, with and without SmartSDR open. This is now the largest unknown.
   - Send a test QSO to MacLoggerDX.
2. **Receive only:** main window with built-in waterfall, mode interface, band and frequency selection, FT8/FT4 decoding, filtering, PSK Reporter.
3. **Normal QSOs:** transmit, basic power setting and power/SWR display, auto-sequencing, ADIF and UDP logging.
4. **Auto-CQ:** caller queue and safety limits, tested in simulation before going on the air.
5. **Multiple stations:** up to three signals, with a check that the transmitted signal is clean.
6. **WSPR:** receive and WSPRnet upload first, then transmit scheduling and band hopping. Can move earlier, since receive does not depend on stages 3-5.
7. **Station control:** station profiles, per-band power, then TGXL and PGXL control.
8. **Icom radios:** IC-7300, then IC-7110.
9. **Windows and Linux releases:** packaging, including the Fortran helper programs, and testing on real machines. Build the helpers on Windows and Linux early to catch problems.
10. **Later, as wanted:** contest modes, Fox/Hound, FST4, Q65, MSK144, then the older modes.

## Stage 1 results

| Check | Result |
|---|---|
| FT8/FT4 decodes against `jt9` | Identical, line for line: 2 real and 40 simulated recordings, 707 decodes |
| WSPR decodes against `wsprd` | Identical on the one sample recording |
| Transmit audio against WSJT-X | Same waveform: correlation 1.0000 (FT8), 0.9999 (FT4) |
| FT8 speed | Final pass took at most 1.1 s on crowded simulated bands |
| Flex receive audio | Works alongside another program: 24 kHz, no packets lost in 5 s |
| Log messages | Read correctly by WSJT-X's own UDP receiver on the same computer |
| Live FT8 decoding from the Flex | Works: 115 decodes in two periods on 20 m |
| Flex transmit | Works: keys, sends audio, makes power, unkeys (operator's test, 5 s, power set to 10 or less) |
| MacLoggerDX over the network | Works by broadcast: the test contact was logged once |
| Running the Flex with no other program open | Works: makes its own slice, receives with no packets lost, and removes the slice on closing |

## Stage 2 progress

- **Working on the live radio:** with or without another radio program open: main window, waterfall with callsign labels, FT8 decoding, following the slice frequency.
- **Written, not yet used on the radio:** the band menu, FT4, sending to PSK Reporter. Its packets match WSJT-X's byte for byte.
- PSK Reporter is off until switched on in Settings, because it publishes the station's callsign and location.

## Stage 3 progress

- **Tested on a simulated radio, in real time:** complete FT8 and FT4 contacts in both directions with matching logs on both sides; STOP; closing while transmitting; high SWR; a radio that refuses to transmit; the transmit filter limit; changing band.
- **The Flex keeps transmitting if the program crashes** (operator's test: still keyed after 5 s; the radio's own transmit timeout is off). So a separate guard process unkeys it: about 0.5 s after a crash, kill or Ctrl-C, and 3 s after a freeze, on the simulated radio. On the real radio the operator reported it stopped within 1 s of a crash (2026-12-31, exact output not seen); a freeze has only been tried on the simulated radio. The radio code refuses to transmit without a guard.
- **The guard cannot help** if the computer loses power, sleeps, or loses its network. Only a transmit timeout in the radio covers that.
- **First contact with the app on the real radio:** made by the operator with Call CQ (2026-12-31). It was logged to the file but not sent to MacLoggerDX, because no logging address had been set. The window now says so in red. With the address set, Resend delivered it to MacLoggerDX.
- **To do:** turn on the radio's transmit timeout, and check that MacLoggerDX logs a new contact without Resend.
- **Not written yet:** WSJT-X status and decode messages for MacLoggerDX's spots.
- After calling a station from the list, transmitting switches off when the contact ends, as in WSJT-X.

## Stage 4 progress

- **Works on the air:** six contacts logged in about nine minutes of automatic CQ (2026-12-31, operator present).
- **How it works:** callers wait in a queue and are worked strongest first (since 1.3.0; before that, in the order they called); then CQ resumes in the same periods. On the simulated radio, two stations answering at once were both worked and logged.
- **Retry limits:** 6 calls to a station that does not reply, or 3 while others wait. A waiting caller is dropped after 3 minutes unheard, or on being heard working someone else.
- **Duplicates:** a station that calls again on the same band is answered but not logged twice. One that missed our RR73 is sent it again.
- **No time limit on CQ:** the operator's decision (2026-12-31), as they are always at the computer. STOP TX, high SWR, a radio fault, a lost connection, and changing band all end CQ mode.

## Stage 5 progress

- **Used on the real radio:** the operator reported that it works both with CQ and with selected stations (2026-12-31).
- **Tested on the simulated radio:** three stations answering one CQ worked together, and three selected stations, one of them in the other periods.
- **Each contact is separate:** its own step, retries, frequency and log entry. A slow one does not delay the others, and a free place goes to the next in the queue.
- **Frequency:** where the station called, or was heard calling CQ. It moves to the nearest gap if it would overlap another of our signals (60 Hz apart for FT8, 100 Hz for FT4).
- **Why that suits WSJT-X callers:** WSJT-X stops calling a station that answers someone else within 50 Hz of the caller's own transmit frequency (`MainWindow::auto_sequence`).
- **Selected stations that are busy** wait until they call CQ or finish, for as long as they are heard.
- **Choosing stations:** double-clicking a station adds it. An earlier version needed a selection and a button, which was clumsy.
- **Not confirmed:** that several signals together are clean, as seen on a second receiver.

## Auto answer

Added at the operator's request (2027-01-01), for use at the controls, like automatic CQ.

- **Order:** the strongest station calling CQ in the period just heard, from those not worked on the band in 8 hours. Callers and chosen stations come first, and a caller takes the place of a station that has not replied to us.
- **Both periods:** it cannot hear the periods it transmits in. So when it starts, when nobody is left, and after 5 minutes, it lets contacts finish and listens to both before choosing. After 5 minutes the other side gets its turn if anyone is calling there, even if weaker; choosing the strongest every time could keep it on one side for hours.
- **Directed CQs are skipped,** such as CQ DX, a continent, a state or a contest. Plain CQ and activities such as SOTA are answered (`FOR_ANYONE` in the engine). CQ POTA has its own switch.
- **Off** at start, and after STOP TX, a lost connection, or a change of band or mode.

## Auto work POTA

Added at the operator's request (2027-01-01), as a checkbox. It works alone, with auto answer, and in CQ mode. Alone, it works those who call us, and stations sending CQ POTA that were not worked on the band in 8 hours, in either period, by auto answer's rules. Busy activators often go from one caller to the next without another CQ. So if one answers someone else, it waits in the queue and is called again after its RR73 or 73, up to 6 calls in all. In CQ mode it hears only the periods between our CQs, comes after those who answer our CQ, and gives up after 3 calls so that CQ goes on.

Until 1.3.1 it did nothing unless CQ mode or auto answer was on, which was not what the operator expected. Since it now transmits by itself, it is no longer remembered: it is off at start and goes off when auto answer would.

## When the radio is not ready

The operator reported that CQ mode stopped partway through (2027-01-01). The radio had refused to transmit, and the app then switched transmitting off for good. The messages recorded afterward show the amplifier doing this twice (`AMP:PG-XL`, the Power Genius); before that, the radio's last reason was the tuner (`AMP:TG`).

- **Now:** it misses the turn and tries again, for at most 10 turns in a row, or 3 transmissions that were prevented or cut short.
- **Still stops at once:** high SWR, and the radio stopping for any other reason, since someone may have stopped it there.
- **Scheduling was checked too:** 20,000 random CQ sessions through the engine never stalled.

## POTA sessions

Added at the operator's request (2027-01-01).

- The operator enters a whole number for each activation. It goes in the `pota_session` field of `log.sqlite`, only while a park is entered. A database from version 1.1.0 gets the field when first opened.
- Export POTA writes that session's ADIF records to a file the operator chooses, never over our own log. It works without a radio.
- **To do:** a save window for Windows and Linux.

## Decisions (2026-12-31)

1. Icom radios: IC-7300 and the new IC-7110.
2. Modes: FT8, FT4 and WSPR now; the design must allow more.
3. Platforms: macOS first; Windows and Linux are end goals.
4. Audience: personal use, possibly friends; not widely published.
5. Logger: MacLoggerDX on another computer on the network, over UDP.
6. Decoders: reuse the WSJT-X Fortran/C code unchanged, run as separate programs; everything else in Rust.
7. Purpose: a single-window workstation for FT8/FT4 QSOs, with the waterfall always visible in the main window.
8. Station control: radio power, TGXL and PGXL, in a later stage.
9. Away from home: a different radio on site, with no remote operation of the home station.

## Still open

1. A name without "WSJT", needed before sharing copies.
2. Whether another program, such as AetherSDR or SmartSDR, will normally be open too. The radio runs firmware 4.3.19.
3. The GitHub repository is public. Keep it so, or make it private and invite friends?
