/* ws-decoder: runs the WSJT-X FT8/FT4 decoder and encoders for the Rust app.
 * Commands arrive on stdin and replies go to stdout. See README.md. */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif

enum { MAX_SAMPLES = 15 * 12000, LINE_MAX_LEN = 1024 };

void ws_init(const char *tmp, int len);
void ws_decode(const int *opts, const char *mycall, const char *mygrid,
               const char *hiscall, const char *hisgrid, const int16_t *samples, int n);
int ws_encode(int mode, const char *text, char *sent, int *tones);

static int16_t samples[MAX_SAMPLES];

/* Copy into a fixed-width, space-padded Fortran string. */
static void pad(char *dst, size_t width, const char *src) {
    size_t n = strlen(src);
    memset(dst, ' ', width);
    memcpy(dst, src, n < width ? n : width);
}

static int mode_code(const char *name) {
    if (!strcmp(name, "FT8")) return 8;
    if (!strcmp(name, "FT4")) return 5;
    if (!strcmp(name, "WSPR")) return 2;
    return 0;
}

/* Returns 0 if the stream can no longer be trusted and the helper must exit. */
static int do_decode(char *args) {
    static const char *keys[] = {"mode", "utc", "stage", "rx", "tx", "low", "high",
                                 "depth", "progress", "ap", "contest", "apwidth", "disk"};
    int opts[13] = {8, 0, 50, 1500, 1500, 200, 4000, 3, 0, 1, 0, 50, 0};
    char mycall[12], mygrid[6], hiscall[12], hisgrid[6];
    long n = -1;
    const char *bad = NULL;
    pad(mycall, 12, ""); pad(mygrid, 6, ""); pad(hiscall, 12, ""); pad(hisgrid, 6, "");

    for (char *tok = strtok(args, " "); tok; tok = strtok(NULL, " ")) {
        char *val = strchr(tok, '=');
        size_t i;
        if (!val) { bad = "malformed option"; continue; }
        *val++ = 0;
        if (!strcmp(tok, "samples")) { n = strtol(val, NULL, 10); continue; }
        if (!strcmp(tok, "mycall")) { pad(mycall, 12, val); continue; }
        if (!strcmp(tok, "mygrid")) { pad(mygrid, 6, val); continue; }
        if (!strcmp(tok, "hiscall")) { pad(hiscall, 12, val); continue; }
        if (!strcmp(tok, "hisgrid")) { pad(hisgrid, 6, val); continue; }
        for (i = 0; i < 13 && strcmp(tok, keys[i]); i++) {}
        if (i == 13) bad = "unknown option";
        else opts[i] = i == 0 ? mode_code(val) : (int)strtol(val, NULL, 10);
    }
    /* Without a valid length we can't tell audio from the next command. */
    if (n < 0 || n > MAX_SAMPLES) { printf("ERROR bad sample count\n"); return 0; }
    if (fread(samples, sizeof samples[0], (size_t)n, stdin) != (size_t)n) return 0;
    if (opts[0] != 8 && opts[0] != 5) bad = "mode must be FT8 or FT4";
    if (bad) { printf("ERROR %s\n", bad); return 1; }

    ws_decode(opts, mycall, mygrid, hiscall, hisgrid, samples, (int)n);
    printf("DONE\n");
    return 1;
}

static void do_encode(char *args) {
    char *text = strchr(args, ' ');
    char msg[37], sent[38] = {0};
    int tones[162], n = 0;
    if (text) {
        *text++ = 0;
        if (strlen(text) <= sizeof msg && mode_code(args)) {
            pad(msg, sizeof msg, text);
            n = ws_encode(mode_code(args), msg, sent, tones);
        }
    }
    if (n <= 0) { printf("ERROR message cannot be encoded\n"); return; }
    for (int i = 36; i >= 0 && (sent[i] == ' ' || sent[i] == 0); i--) sent[i] = 0;
    printf("TONES");
    for (int i = 0; i < n; i++) printf(" %d", tones[i]);
    printf("\nSENT %s\nDONE\n", sent);
}

int main(int argc, char **argv) {
    char line[LINE_MAX_LEN];
    const char *tmp = argc > 1 ? argv[1] : ".";
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    ws_init(tmp, (int)strlen(tmp));
    printf("READY 1\n");
    fflush(stdout);
    while (fgets(line, sizeof line, stdin)) {
        int ok = 1;
        if (!strchr(line, '\n')) { printf("ERROR line too long\n"); fflush(stdout); return 1; }
        line[strcspn(line, "\r\n")] = 0;
        if (!strncmp(line, "DECODE ", 7)) ok = do_decode(line + 7);
        else if (!strncmp(line, "ENCODE ", 7)) do_encode(line + 7);
        else if (!strcmp(line, "QUIT")) return 0;
        else printf("ERROR unknown command\n");
        fflush(stdout);
        if (!ok) return 1;
    }
    return 0;
}
