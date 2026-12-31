# ws-decoder

Runs the WSJT-X FT8/FT4 decoder and message encoders for the Rust app. It
replaces the part of WSJT-X's `jt9` that needs Qt shared memory.

    ws-decoder <scratch folder>

It prints `READY 1`, then handles one command at a time from standard input.
Each reply ends with `DONE`, or is a single `ERROR <reason>` line.

| Command | Reply |
|---|---|
| `DECODE key=value ... samples=N`, a newline, then N 16-bit samples at 12 kHz | decoded lines, in WSJT-X's format |
| `ENCODE FT8\|FT4\|WSPR <message>` | `TONES 3 1 4 ...` and `SENT <message as others will decode it>` |
| `QUIT` | none |

DECODE keys: `mode utc stage rx tx low high depth progress ap contest apwidth
disk mycall mygrid hiscall hisgrid`. `stage` is the amount of audio so far in
steps of 3456 samples: 41, 47 then 50 for FT8, and 21 for FT4. Samples use the
computer's own byte order.

The helper exits if a command leaves the stream in doubt. Start a new one.
