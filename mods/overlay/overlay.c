/*
 * overlay.dll: draws a 3D track map and a speedometer inside Split/Second.
 *
 * Inject into the running game with ../telemetry-log's inject_pid.exe:
 *
 *   inject_pid.exe <pid> overlay.dll        (eject.exe <pid> to unload)
 *
 * It hooks IDirect3DDevice9::Present and draws over each finished frame.
 * Everything it shows is read from the game's memory with the addresses in
 * docs/game-internals.md: the cars, their handling block and the camera.
 * Over the whole screen it draws the road edges, your trail, the cars and
 * their names in the game camera's own projection (its position, axes and
 * field of view), so they sit on the real road if the projection is exact.
 * The map panel is a top-down view centred on you, the camera's heading up.
 *
 * Text is drawn in the game's own HUD font, read from the game's memory
 * (game_font()); overlay-font.bin, if present, stands in until it is found.
 * Data files, next to the DLL (make_data.py writes them):
 *   overlay-font.bin   glyph atlas (optional, see above)
 *   overlay-track.bin  track centreline in game coordinates (optional)
 * Log: overlay.log next to the DLL.
 *
 * Keys: F8 shows or hides the overlay, F9 zooms the map, F10 turns the
 * full-screen projection off and on, F11 picks how the camera's two angles
 * are read as the field of view.
 */
#define CINTERFACE
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d9.h>
#include <math.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#pragma comment(lib, "d3d9.lib")
#pragma comment(lib, "user32.lib")

/* ---- Game addresses (docs/game-internals.md) ---------------------------- */

#define RUN_STATE 0x00D66B14u
#define RUN_STATE_VTABLE 0x00BA36A4u
#define HANDLING_TABLE 0x00D6A04Cu
#define HANDLING_STRIDE 0xFA8u
#define CAMERA_MANAGER 0x00D67710u
#define CAMERA_VIEW 0x430u

/* ---- Logging ------------------------------------------------------------- */

static HMODULE g_module;
static char g_dir[MAX_PATH];
static FILE *g_log;

static void say(const char *fmt, ...) {
    if (!g_log) return;
    SYSTEMTIME t;
    GetLocalTime(&t);
    fprintf(g_log, "%02d:%02d:%02d.%03d ", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds);
    va_list ap;
    va_start(ap, fmt);
    vfprintf(g_log, fmt, ap);
    va_end(ap);
    fputc('\n', g_log);
    fflush(g_log);
}

/* ---- Reading the game's memory ------------------------------------------ */

static int peek(DWORD address, void *out, size_t size) {
    if (address < 0x10000) return 0;
    __try {
        memcpy(out, (const void *)(UINT_PTR)address, size);
        return 1;
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        return 0;
    }
}

static DWORD word(DWORD address) {
    DWORD value = 0;
    return peek(address, &value, 4) ? value : 0;
}

typedef struct {
    int slot, local, ai, handling, drifting;
    int wrecked; /* handling block +0xF60: 7 driving, 2 from a wreck to the respawn */
    DWORD state;
    float steer, brake, accel;
    float pos[3];
    float rot[3][4]; /* rows: left, up, nose */
    float vel[3];
    float mph, slip;
    char name[33]; /* player record +0x78 */
    int has_box;
    float box_min[3], box_max[3]; /* bounding box in the car's frame, handling +0xF2C/+0xF3C */
} Car;

static int finite3(const float *v) {
    return isfinite(v[0]) && isfinite(v[1]) && isfinite(v[2]);
}

static int read_cars(Car *cars, int max) {
    if (word(RUN_STATE) != RUN_STATE_VTABLE) return 0;
    DWORD race = word(RUN_STATE + 0x10);
    DWORD sub = race ? word(race + 0x14) : 0;
    if (!sub) return 0;
    DWORD updaters = word(sub + 0x130), groups = word(sub + 0x134);
    DWORD count = updaters ? word(updaters + 4) : 0;
    if (!groups || count == 0 || count > 16) return 0;
    DWORD handling = word(HANDLING_TABLE);
    int n = 0;
    for (DWORD i = 0; i < count && n < max; i++) {
        DWORD updater = word(updaters + 8 + 4 * i);
        if (!updater) continue;
        DWORD slot = word(updater + 0x14);
        DWORD net = word(updater + 0x20);
        DWORD player = net ? word(net + 0x18) : 0;
        DWORD table = word(groups + 0x20 + 0x20 * i);
        BYTE flags;
        if (!player || !table || slot > 15 || !peek(player + 0x6C, &flags, 1)) continue;
        DWORD v = word(table + 4 + 4 * slot);
        if (!v) continue;
        Car *c = &cars[n];
        memset(c, 0, sizeof *c);
        c->slot = (int)slot;
        c->local = !(flags & 0x10);
        c->ai = (flags & 0x08) != 0;
        if (!peek(player + 0x78, c->name, 32)) c->name[0] = 0;
        c->name[32] = 0;
        for (char *ch = c->name; *ch; ch++)
            if (*ch < 32 || *ch > 126) *ch = '?';
        if (!peek(v + 0x500, &c->steer, 4) || !peek(v + 0x518, &c->brake, 4) ||
            !peek(v + 0x538, &c->accel, 4) || !peek(v + 0x67C, &c->state, 4) ||
            !peek(v + 0x175C, c->pos, 12) || !peek(v + 0x177C, c->rot, 48) ||
            !peek(v + 0x17BC, c->vel, 12) || !finite3(c->pos) || !finite3(c->vel))
            continue;
        if (handling) {
            DWORD block = handling + HANDLING_STRIDE * slot;
            BYTE drifting;
            int car_state = 0;
            if (peek(block + 0xF4C, &c->mph, 4) && peek(block + 0xF58, &c->slip, 4) &&
                peek(block + 0xF88, &drifting, 1)) {
                c->drifting = drifting != 0;
                c->wrecked = peek(block + 0xF60, &car_state, 4) && car_state == 2;
                c->handling = 1;
            }
            c->has_box = peek(block + 0xF2C, c->box_min, 12) && peek(block + 0xF3C, c->box_max, 12) &&
                         finite3(c->box_min) && finite3(c->box_max) &&
                         c->box_max[0] > c->box_min[0] && c->box_max[2] - c->box_min[2] < 30.0f;
        }
        n++;
    }
    return n;
}

/* Race progress, per game-logic index (the slot). */
typedef struct {
    int laps, total_laps;
    float distance, lap_length, time;
} Progress;

static int read_progress(Progress *out, int max) {
    if (word(RUN_STATE) != RUN_STATE_VTABLE) return 0;
    DWORD race = word(RUN_STATE + 0x10);
    DWORD sub = race ? word(race + 0x14) : 0;
    DWORD logic = sub ? word(sub + 0xE4) : 0; /* GameLogicNew::cGameLogic */
    if (!logic || word(logic) != 0x00BA9A74u) return 0;
    DWORD n = word(logic + 0x18), players = word(logic + 0x1C); /* count, cPlayerLogic* array */
    if (n == 0 || n > (DWORD)max || !players) return 0;
    for (DWORD i = 0; i < n; i++) {
        Progress *p = &out[i];
        memset(p, 0, sizeof *p);
        p->laps = -1;
        DWORD player = word(players + 4 * i); /* cPlayerLogic, vtable 0xBA63D4 */
        if (word(player) != 0x00BA63D4u) player = 0;
        DWORD track = player ? word(player + 0xB0) : 0;
        DWORD output = track ? word(track + 0x2C) : 0; /* cTrackLogicOutput */
        DWORD laps = player ? word(player + 0xB4) : 0; /* cLaps */
        if (!output || word(output) != 0x00BA7AB4u || !laps || word(laps) != 0x00BA8DE8u) continue;
        if (!peek(output + 0x24, &p->distance, 4) || !peek(output + 0x2C, &p->lap_length, 4) ||
            !peek(laps + 0x3C, &p->laps, 4) || !peek(laps + 0x8C, &p->total_laps, 4) ||
            !peek(laps + 0xBC, &p->time, 4))
            p->laps = -1;
    }
    /* The local player's own cLaps can hold 0xDEADBEEF for the lap count
       and garbage for the timer (seen online, 2026-12-07): take the race's
       lap count, and the longest timer, from the cars that have them. */
    int total = 0;
    float longest = 0;
    for (DWORD i = 0; i < n; i++) {
        /* The total itself is readable even on sentinel slots
           (all three read laps=-1, total=2 in one race), so take
           it (and the timer) from every slot, sentinel or not. */
        if (out[i].total_laps > 0 && out[i].total_laps < 100) total = out[i].total_laps;
        if (isfinite(out[i].time) && out[i].time > longest && out[i].time < 100000.0f) longest = out[i].time;
    }
    for (DWORD i = 0; i < n; i++) {
        if (out[i].laps < 0) {
            /* Pre-start sentinel: with every timer still zero the
               race has not begun, so lap 0 is the true count
               (the standings header otherwise comes and goes
               with the local cLaps DEADBEEF value). */
            if (longest == 0) out[i].laps = 0;
            if (!(out[i].total_laps > 0 && out[i].total_laps < 100)) out[i].total_laps = total;
            continue;
        }
        if (!(out[i].total_laps > 0 && out[i].total_laps < 100)) out[i].total_laps = total;
        if (!isfinite(out[i].time) || out[i].time < 0 || out[i].time >= 100000.0f) out[i].time = longest;
        if (out[i].laps > 99) out[i].laps = -1;
    }
    return (int)n;
}

/* Gear and RPM come from the engine sound's own gearbox (docs/game-internals.md,
   "Gear and engine RPM"): one audio state per engine-sound settings index;
   the player's is the one whose speed matches the car's. */
#define ENGINE_STATES 0x00D8CD50u
#define ENGINE_STRIDE 0x7C8u
typedef struct {
    int gear, gears, shown; /* shown: the gear as heard, counting top-gear loops */
    float rpm, shift_rpm, max_rpm, input, band_low, band_high;
} Engine;

static int read_engine(float mph, Engine *e) {
    int best = -1;
    float best_d = 15.0f;
    for (int i = 0; i < 8; i++) {
        DWORD base = ENGINE_STATES + ENGINE_STRIDE * i;
        int gears = (int)word(base + 0x33C);
        float speed;
        if (gears < 1 || gears > 7 || !peek(base + 0x758, &speed, 4) || !isfinite(speed)) continue;
        float d = fabsf(speed - mph);
        if (d < best_d) best_d = d, best = i;
    }
    if (best < 0) best = 0; /* the player's was index 0 when checked */
    DWORD base = ENGINE_STATES + ENGINE_STRIDE * best;
    e->gears = (int)word(base + 0x33C);
    e->gear = (int)word(base + 0x698);
    if (e->gears < 1 || e->gears > 7 || e->gear < 1 || e->gear > e->gears) return 0;
    if (!peek(base + 0x684, &e->rpm, 4) || !peek(base + 0x6B4, &e->shift_rpm, 4) ||
        !peek(base + 0x758, &e->input, 4) || !peek(base + 0x6C4, &e->band_low, 4) ||
        !peek(base + 0x6C8, &e->band_high, 4))
        return 0;
    if (!isfinite(e->rpm) || e->rpm < 0 || e->rpm > 20000) return 0;
    e->max_rpm = 0;
    for (int g = 1; g <= e->gears; g++) {
        float high;
        if (peek(base + 0x328 + 0x2C * g + 0x1C, &high, 4) && isfinite(high) && high < 20000 && high > e->max_rpm)
            e->max_rpm = high;
    }
    if (e->max_rpm < 3000) e->max_rpm = 6000;
    if (e->rpm > e->max_rpm) e->max_rpm = e->rpm;

    /* Past the top of the last gear's band the sound shifts up again without
       a new gear: the gear-up callback (0x85EF00) takes the band's width off
       its speed input and keeps the gear number. Count those loops, so the
       gear shown is the one heard (a 4-gear set gives 5, 6, ... at speed). */
    static int loops, last_gear;
    static float last_input;
    float width = e->band_high - e->band_low;
    if (e->gear < e->gears) loops = 0;
    else if (last_gear == e->gears && width > 1 && last_input - e->input > width * 0.6f) loops++;
    last_gear = e->gear;
    last_input = e->input;
    e->shown = e->gear + loops;
    return 1;
}

/* rows: position, left, up, forward; then the two angles */
static float g_cam_angles[2];
static int read_camera(float cam[4][4]) {
    DWORD manager = word(CAMERA_MANAGER);
    if (!manager || !peek(manager + CAMERA_VIEW, cam, 64) ||
        !peek(manager + CAMERA_VIEW + 0x40, g_cam_angles, 8))
        return 0;
    return finite3(cam[0]) && finite3(cam[3]);
}

/* ---- Vector helpers ------------------------------------------------------ */

static float dot3(const float *a, const float *b) { return a[0] * b[0] + a[1] * b[1] + a[2] * b[2]; }
static float len3(const float *a) { return sqrtf(dot3(a, a)); }
static float clampf(float v, float lo, float hi) { return v < lo ? lo : v > hi ? hi : v; }

/* ---- Batched drawing ----------------------------------------------------- */

typedef struct {
    float x, y, z, rhw;
    DWORD colour;
    float u, v;
} Vtx;
#define VTX_FVF (D3DFVF_XYZRHW | D3DFVF_DIFFUSE | D3DFVF_TEX1)
#define COL(r, g, b, a) D3DCOLOR_ARGB((a), (r), (g), (b))

/* Drawn in this order: panels, map (clipped to its panel), bars, text. */
enum { L_WORLD, L_BG, L_MAP, L_FG, L_TEXT, L_COUNT };
static int g_world_layer = L_MAP; /* where world_line and world_poly draw */
typedef struct {
    Vtx *v;
    int n, cap;
} Layer;
static Layer g_layers[L_COUNT];
static RECT g_map_rect, g_label_bounds;

static void put(int layer, float x, float y, DWORD colour, float u, float v) {
    Layer *l = &g_layers[layer];
    if (l->n == l->cap) {
        int cap = l->cap ? l->cap * 2 : 4096;
        Vtx *grown = (Vtx *)realloc(l->v, sizeof(Vtx) * cap);
        if (!grown) return;
        l->v = grown;
        l->cap = cap;
    }
    Vtx *o = &l->v[l->n++];
    o->x = x - 0.5f;
    o->y = y - 0.5f;
    o->z = 0.0f;
    o->rhw = 1.0f;
    o->colour = colour;
    o->u = u;
    o->v = v;
}

static void tri(int layer, float x0, float y0, float x1, float y1, float x2, float y2, DWORD c) {
    put(layer, x0, y0, c, 0, 0);
    put(layer, x1, y1, c, 0, 0);
    put(layer, x2, y2, c, 0, 0);
}

static void quad(int layer, const float *xy, DWORD c) { /* 4 points, in order */
    tri(layer, xy[0], xy[1], xy[2], xy[3], xy[4], xy[5], c);
    tri(layer, xy[0], xy[1], xy[4], xy[5], xy[6], xy[7], c);
}

static void rect(int layer, float x, float y, float w, float h, DWORD c) {
    float xy[8] = {x, y, x + w, y, x + w, y + h, x, y + h};
    quad(layer, xy, c);
}

static void line(int layer, float x0, float y0, float x1, float y1, float width, DWORD c) {
    float dx = x1 - x0, dy = y1 - y0, l = sqrtf(dx * dx + dy * dy);
    if (l < 0.01f) return;
    float nx = -dy / l * width * 0.5f, ny = dx / l * width * 0.5f;
    float xy[8] = {x0 + nx, y0 + ny, x1 + nx, y1 + ny, x1 - nx, y1 - ny, x0 - nx, y0 - ny};
    quad(layer, xy, c);
}

/* ---- Text ---------------------------------------------------------------- */

typedef struct {
    int cell_w, cell_h, cols, rows, w, h, pad;
    WORD advance[95];
    BYTE *alpha;
} Font;
static Font g_font, g_game_atlas; /* g_game_atlas: filled by game_font_thread */
static volatile LONG g_game_font; /* 0 not tried, 1 searching, 2 found, 3 not found, 4 in use */
static IDirect3DTexture9 *g_texture;
static IDirect3DDevice9 *g_texture_device;

static void *load_file(const char *name, size_t *size) {
    char path[MAX_PATH];
    snprintf(path, sizeof path, "%s\\%s", g_dir, name);
    FILE *f = fopen(path, "rb");
    if (!f) return NULL;
    fseek(f, 0, SEEK_END);
    long n = ftell(f);
    fseek(f, 0, SEEK_SET);
    void *data = n > 0 ? malloc((size_t)n) : NULL;
    if (data && fread(data, 1, (size_t)n, f) != (size_t)n) {
        free(data);
        data = NULL;
    }
    fclose(f);
    if (data) *size = (size_t)n;
    return data;
}

static void load_font(void) {
    size_t size = 0;
    BYTE *data = (BYTE *)load_file("overlay-font.bin", &size);
    WORD h[7];
    if (!data || size < 18 + 190 || memcmp(data, "SSF2", 4) != 0) {
        say("no overlay-font.bin (SSF2): text is off");
        free(data);
        return;
    }
    memcpy(h, data + 4, 14);
    if (size < 18 + 190 + (size_t)h[4] * h[5]) {
        say("overlay-font.bin is short");
        free(data);
        return;
    }
    g_font.cell_w = h[0];
    g_font.cell_h = h[1];
    g_font.cols = h[2];
    g_font.rows = h[3];
    g_font.w = h[4];
    g_font.h = h[5];
    g_font.pad = h[6];
    memcpy(g_font.advance, data + 18, 190);
    g_font.alpha = data + 18 + 190;
    say("font: cells %dx%d, atlas %dx%d", g_font.cell_w, g_font.cell_h, g_font.w, g_font.h);
}

/* ---- The game's own font, from its memory -------------------------------

   The game's Scaleform fonts are objects with the vtable GAME_FONT_VTABLE,
   one per loaded font (found 2026-12-07; docs/game-internals.md, "Fonts"):
     +0x10 ascent, +0x14 descent, +0x18 leading (floats, 1024 units an em)
     +0x20 the name (char *)
     +0x28 glyphs (pointer array), +0x2C their count
     +0x34 code table: u32 count, u32 mask, then mask+1 entries of
           {s32 next (-2 empty), u16 code, u16 glyph}
     +0x38 per glyph 12 bytes: f32 advance (em/1024), then the bounds
   A glyph object holds at +0x30 a pointer to its outline, a SWF DefineFont3
   shape (twentieths of the em/1024 units) after a 2-byte header, 3 bytes
   if the first byte has bit 3 set. Every ASCII glyph of PositecBold-Italic
   matched the font file byte for byte. */

#define GAME_FONT_VTABLE 0x00C3CA7Cu
#define GAME_FONT_NAME "PositecBold-Italic"
#define ATLAS_SIZE 64 /* em height (ascent + descent) of a cell, pixels */

typedef struct {
    const BYTE *p;
    size_t bit, bits;
    int bad;
} Bits;

static unsigned bits_u(Bits *b, int n) {
    unsigned v = 0;
    for (int i = 0; i < n; i++) {
        if (b->bit >= b->bits) {
            b->bad = 1;
            return 0;
        }
        v = v << 1 | (b->p[b->bit >> 3] >> (7 - (b->bit & 7)) & 1);
        b->bit++;
    }
    return v;
}

static int bits_s(Bits *b, int n) {
    unsigned v = bits_u(b, n);
    return n && v >> (n - 1) ? (int)v - (1 << n) : (int)v;
}

typedef struct {
    float x0, y0, x1, y1;
} Edge;

typedef struct {
    Edge *e;
    int n, cap;
} Edges;

static void edge_add(Edges *es, float x0, float y0, float x1, float y1) {
    if (y0 == y1) return;
    if (es->n == es->cap) {
        int cap = es->cap ? es->cap * 2 : 256;
        Edge *e = (Edge *)realloc(es->e, cap * sizeof *e);
        if (!e) return;
        es->e = e;
        es->cap = cap;
    }
    es->e[es->n++] = (Edge){x0, y0, x1, y1};
}

/* A glyph's outline as closed edges, in pixels: (ox, oy) is the origin on
   the baseline, k pixels per shape unit. */
static int glyph_edges(const BYTE *shape, size_t len, float ox, float oy, float k, Edges *es) {
    Bits b = {shape, 0, len * 8, 0};
    int fill_bits = (int)bits_u(&b, 4), line_bits = (int)bits_u(&b, 4);
    float x = 0, y = 0, sx = 0, sy = 0;
    int open = 0;
    for (int guard = 0; guard < 4096 && !b.bad; guard++) {
        if (!bits_u(&b, 1)) {
            unsigned flags = bits_u(&b, 5);
            if (!flags) break;
            if (flags & 1) {
                int n = (int)bits_u(&b, 5);
                if (open) edge_add(es, ox + x * k, oy + y * k, ox + sx * k, oy + sy * k);
                x = sx = (float)bits_s(&b, n);
                y = sy = (float)bits_s(&b, n);
                open = 1;
            }
            if (flags & 2) bits_u(&b, fill_bits);
            if (flags & 4) bits_u(&b, fill_bits);
            if (flags & 8) bits_u(&b, line_bits);
            if (flags & 16) return 0; /* new styles: never in a font */
        } else if (bits_u(&b, 1)) { /* straight */
            int n = (int)bits_u(&b, 4) + 2;
            float nx = x, ny = y;
            if (bits_u(&b, 1)) {
                nx += (float)bits_s(&b, n);
                ny += (float)bits_s(&b, n);
            } else if (bits_u(&b, 1)) {
                ny += (float)bits_s(&b, n);
            } else {
                nx += (float)bits_s(&b, n);
            }
            edge_add(es, ox + x * k, oy + y * k, ox + nx * k, oy + ny * k);
            x = nx;
            y = ny;
        } else { /* quadratic */
            int n = (int)bits_u(&b, 4) + 2;
            float cx = x + (float)bits_s(&b, n), cy = y + (float)bits_s(&b, n);
            float ax = cx + (float)bits_s(&b, n), ay = cy + (float)bits_s(&b, n);
            float px = x, py = y;
            for (int i = 1; i <= 8; i++) {
                float t = i / 8.0f, u = 1 - t;
                float qx = u * u * x + 2 * u * t * cx + t * t * ax, qy = u * u * y + 2 * u * t * cy + t * t * ay;
                edge_add(es, ox + px * k, oy + py * k, ox + qx * k, oy + qy * k);
                px = qx;
                py = qy;
            }
            x = ax;
            y = ay;
        }
    }
    if (open) edge_add(es, ox + x * k, oy + y * k, ox + sx * k, oy + sy * k);
    return !b.bad;
}

static int cmp_float(const void *a, const void *b) {
    float d = *(const float *)a - *(const float *)b;
    return (d > 0) - (d < 0);
}

/* Even-odd fill of the edges into an alpha image: 8 rows a pixel, exact
   coverage across. */
static void fill_edges(const Edges *es, BYTE *alpha, int stride, int w, int h) {
    enum { SUB = 8 };
    float *cover = (float *)calloc((size_t)w, sizeof *cover);
    float *xs = (float *)malloc((size_t)(es->n + 1) * sizeof *xs);
    if (!cover || !xs) {
        free(cover);
        free(xs);
        return;
    }
    for (int py = 0; py < h; py++) {
        memset(cover, 0, (size_t)w * sizeof *cover);
        for (int sub = 0; sub < SUB; sub++) {
            float y = py + (sub + 0.5f) / SUB;
            int n = 0;
            for (int i = 0; i < es->n; i++) {
                const Edge *e = &es->e[i];
                if ((e->y0 <= y) != (e->y1 <= y))
                    xs[n++] = e->x0 + (y - e->y0) * (e->x1 - e->x0) / (e->y1 - e->y0);
            }
            qsort(xs, (size_t)n, sizeof *xs, cmp_float);
            for (int i = 0; i + 1 < n; i += 2) {
                float a = xs[i] < 0 ? 0 : xs[i], z = xs[i + 1] > w ? (float)w : xs[i + 1];
                for (int px = (int)a; px < w && px < z; px++) {
                    float l = px > a ? (float)px : a, r = px + 1 < z ? (float)(px + 1) : z;
                    if (r > l) cover[px] += (r - l) / SUB;
                }
            }
        }
        for (int px = 0; px < w; px++) {
            float c = cover[px] > 1 ? 1 : cover[px];
            alpha[py * stride + px] = (BYTE)(c * 255 + 0.5f);
        }
    }
    free(cover);
    free(xs);
}

static int power_of_two(int n) {
    int p = 1;
    while (p < n) p <<= 1;
    return p;
}

/* The game's font object, or 0: a scan of the game's writable memory. */
static DWORD find_game_font(void) {
    MEMORY_BASIC_INFORMATION mbi;
    for (BYTE *a = (BYTE *)0x10000; a < (BYTE *)0x7FFF0000; a = (BYTE *)mbi.BaseAddress + mbi.RegionSize) {
        if (!VirtualQuery(a, &mbi, sizeof mbi)) break;
        if (mbi.State != MEM_COMMIT || mbi.Type != MEM_PRIVATE || mbi.Protect != PAGE_READWRITE) continue;
        const DWORD *p = (const DWORD *)mbi.BaseAddress;
        size_t n = mbi.RegionSize / 4;
        __try {
            for (size_t i = 0; i + 20 <= n; i++) {
                if (p[i] != GAME_FONT_VTABLE) continue;
                char name[sizeof GAME_FONT_NAME];
                if (peek(p[i + 8], name, sizeof name) && memcmp(name, GAME_FONT_NAME, sizeof name) == 0)
                    return (DWORD)(UINT_PTR)&p[i];
            }
        } __except (EXCEPTION_EXECUTE_HANDLER) {
        }
    }
    return 0;
}

/* Draws the game font's ASCII glyphs into an atlas laid out like
   overlay-font.bin's (make_data.py's font_atlas). */
static int load_game_font(void) {
    DWORD font = find_game_font();
    if (!font) return 0;
    float ascent = 0, descent = 0;
    DWORD glyphs = word(font + 0x28), count = word(font + 0x2C), table = word(font + 0x34),
          advances = word(font + 0x38);
    if (!peek(font + 0x10, &ascent, 4) || !peek(font + 0x14, &descent, 4) || !(ascent > 0) ||
        !(descent >= 0) || ascent + descent > 1e5f || !count || count > 0xFFFF)
        return 0;
    DWORD mask = word(table + 4);
    if (mask > 0xFFFF) return 0;
    int index[95];
    float advance[95];
    for (int c = 0; c < 95; c++) index[c] = -1;
    for (DWORD e = 0; e <= mask; e++) {
        struct {
            int next;
            WORD code, glyph;
        } entry;
        if (!peek(table + 8 + 8 * e, &entry, 8)) return 0;
        if (entry.next != -2 && entry.code >= 32 && entry.code < 127 && entry.glyph < count)
            index[entry.code - 32] = entry.glyph;
    }
    float scale = ATLAS_SIZE / (ascent + descent), widest = 0; /* pixels per em/1024 unit */
    for (int c = 0; c < 95; c++) {
        advance[c] = 0;
        if (index[c] >= 0 && peek(advances + 12 * (DWORD)index[c], &advance[c], 4) && advance[c] > widest &&
            advance[c] < 1e5f)
            widest = advance[c];
    }
    int pad = ATLAS_SIZE / 4, cell_w = (int)(widest * scale) + 2 * pad, cell_h = ATLAS_SIZE + 2;
    int cols = 16, rows = 6, w = power_of_two(cols * cell_w), h = power_of_two(rows * cell_h);
    BYTE *alpha = (BYTE *)calloc((size_t)w * h, 1);
    if (!alpha) return 0;
    Edges es = {0};
    int drawn = 0;
    for (int c = 0; c < 95; c++) {
        DWORD glyph, shape;
        BYTE buf[4096];
        if (index[c] < 0 || !(glyph = word(glyphs + 4 * (DWORD)index[c])) || !(shape = word(glyph + 0x30)) ||
            !peek(shape, buf, 3))
            continue;
        DWORD head = buf[0] & 8 ? 3 : 2;
        size_t len = sizeof buf;
        while (len > 64 && !peek(shape + head, buf, len)) len /= 2; /* near the end of a block */
        if (len <= 64 && !peek(shape + head, buf, len)) continue;
        es.n = 0;
        if (!glyph_edges(buf, len, (float)pad, 1 + ascent * scale, scale / 20, &es)) continue;
        fill_edges(&es, alpha + (c / cols * cell_h) * w + c % cols * cell_w, w, cell_w, cell_h);
        drawn++;
    }
    free(es.e);
    if (drawn < 90) {
        say("game font: only %d of 95 glyphs drawn, not used", drawn);
        free(alpha);
        return 0;
    }
    Font *f = &g_game_atlas;
    f->cell_w = cell_w;
    f->cell_h = cell_h;
    f->cols = cols;
    f->rows = rows;
    f->w = w;
    f->h = h;
    f->pad = pad;
    for (int c = 0; c < 95; c++) f->advance[c] = (WORD)(advance[c] * scale + 0.5f);
    f->alpha = alpha;
    say("font: %s from the game's memory (%p), %d glyphs, cells %dx%d, atlas %dx%d", GAME_FONT_NAME,
        (void *)(UINT_PTR)font, drawn, cell_w, cell_h, w, h);
    return 1;
}

static DWORD WINAPI game_font_thread(LPVOID unused) {
    (void)unused;
    InterlockedExchange(&g_game_font, load_game_font() ? 2 : 3);
    return 0;
}

/* Looks for the game's font on its own thread: at injection, and again at a
   race's start if it was not there yet (the game loads its fonts early). */
static void want_game_font(void) {
    if (InterlockedCompareExchange(&g_game_font, 1, 0) != 0 && InterlockedCompareExchange(&g_game_font, 1, 3) != 3)
        return;
    HANDLE t = CreateThread(NULL, 0, game_font_thread, NULL, 0, NULL);
    if (t) CloseHandle(t);
    else InterlockedExchange(&g_game_font, 3);
}

static void ensure_texture(IDirect3DDevice9 *device) {
    /* The game's font, once found, replaces overlay-font.bin's atlas here, on
       the thread that draws. */
    if (InterlockedCompareExchange(&g_game_font, 4, 2) == 2) {
        if (g_texture) IDirect3DTexture9_Release(g_texture);
        g_font = g_game_atlas; /* overlay-font.bin's atlas, if loaded, is left (small) */
        g_texture = NULL;
    }
    if (!g_font.alpha || (g_texture && g_texture_device == device)) return;
    /* A texture from another device is leaked rather than released here. */
    g_texture = NULL;
    g_texture_device = device;
    if (FAILED(IDirect3DDevice9_CreateTexture(device, g_font.w, g_font.h, 1, 0, D3DFMT_A8R8G8B8,
                                              D3DPOOL_MANAGED, &g_texture, NULL))) {
        say("CreateTexture failed");
        g_texture = NULL;
        return;
    }
    D3DLOCKED_RECT locked;
    if (FAILED(IDirect3DTexture9_LockRect(g_texture, 0, &locked, NULL, 0))) {
        IDirect3DTexture9_Release(g_texture);
        g_texture = NULL;
        return;
    }
    for (int y = 0; y < g_font.h; y++) {
        DWORD *row = (DWORD *)((BYTE *)locked.pBits + y * locked.Pitch);
        for (int x = 0; x < g_font.w; x++)
            row[x] = ((DWORD)g_font.alpha[y * g_font.w + x] << 24) | 0x00FFFFFF;
    }
    IDirect3DTexture9_UnlockRect(g_texture, 0);
}

static float text_width(float size, const char *s) {
    if (!g_font.cell_h) return 0;
    float w = 0;
    for (; *s; s++) {
        int index = (unsigned char)*s - 32;
        if (index >= 0 && index < 95) w += g_font.advance[index];
    }
    return w * size / g_font.cell_h;
}

/* size is the line height in pixels; returns the x after the text */
static float text(float x, float y, float size, DWORD c, const char *s) {
    if (!g_font.cell_h) return x;
    float scale = size / g_font.cell_h, w = g_font.cell_w * scale, pad = g_font.pad * scale;
    for (; *s; s++) {
        int index = (unsigned char)*s - 32;
        if (index < 0 || index >= 95) continue;
        if (index > 0) {
            float u0 = (float)(index % g_font.cols * g_font.cell_w) / g_font.w;
            float v0 = (float)(index / g_font.cols * g_font.cell_h) / g_font.h;
            float u1 = u0 + (float)g_font.cell_w / g_font.w, v1 = v0 + (float)g_font.cell_h / g_font.h;
            float x0 = x - pad;
            put(L_TEXT, x0, y, c, u0, v0);
            put(L_TEXT, x0 + w, y, c, u1, v0);
            put(L_TEXT, x0 + w, y + size, c, u1, v1);
            put(L_TEXT, x0, y, c, u0, v0);
            put(L_TEXT, x0 + w, y + size, c, u1, v1);
            put(L_TEXT, x0, y + size, c, u0, v1);
        }
        x += g_font.advance[index] * scale;
    }
    return x;
}

/* Text with a soft halo, like the game's own HUD lettering. */
static float glow_text(float x, float y, float size, DWORD c, DWORD glow, const char *s) {
    static const float ring[8][2] = {{1, 0}, {-1, 0}, {0, 1}, {0, -1},
                                     {0.7f, 0.7f}, {-0.7f, 0.7f}, {0.7f, -0.7f}, {-0.7f, -0.7f}};
    for (int r = 1; r <= 2; r++) {
        float d = size * 0.035f * r;
        for (int k = 0; k < 8; k++) text(x + ring[k][0] * d, y + ring[k][1] * d, size, glow, s);
    }
    return text(x, y, size, c, s);
}

/* ---- Style: the game's HUD is white, cyan accents, red for the place ---- */

#define C_PANEL COL(6, 14, 26, 150)
#define C_ACCENT COL(47, 211, 245, 255)
#define C_WHITE COL(255, 255, 255, 255)
#define C_LABEL COL(140, 200, 228, 255)
#define C_DIM COL(120, 150, 170, 255)
#define C_RED COL(240, 48, 60, 255)
#define C_DRIFT COL(251, 146, 60, 255)
#define C_TRACK COL(30, 50, 70, 220)

#define C_GLOW COL(47, 211, 245, 34)
#define C_GLOW_RED COL(240, 48, 60, 44)

/* A ring segment between radii r0 and r1, angles a0 to a1 (radians, screen
   space: 0 to the right, growing clockwise). */
static void arc(int layer, float cx, float cy, float r0, float r1, float a0, float a1, DWORD c) {
    int n = (int)(fabsf(a1 - a0) / 0.04f) + 1;
    for (int i = 0; i < n; i++) {
        float t0 = a0 + (a1 - a0) * i / n, t1 = a0 + (a1 - a0) * (i + 1) / n;
        float xy[8] = {cx + cosf(t0) * r0, cy + sinf(t0) * r0, cx + cosf(t0) * r1, cy + sinf(t0) * r1,
                       cx + cosf(t1) * r1, cy + sinf(t1) * r1, cx + cosf(t1) * r0, cy + sinf(t1) * r0};
        quad(layer, xy, c);
    }
}

/* A panel: translucent navy with a cyan line along its top. */
static void panel(float x, float y, float w, float h, float ui) {
    rect(L_BG, x, y, w, h, C_PANEL);
    rect(L_BG, x, y, w, 3 * ui, C_ACCENT);
}

/* ---- Track ----------------------------------------------------------------- */

/* The road: nodes with edge points, joined by links. Read from the game's
   AI track graph when there is one, else from overlay-track.bin. */
#define MAX_NODES 4096
typedef struct {
    int n, links, from_game;
    float centre[MAX_NODES][3], left[MAX_NODES][3], right[MAX_NODES][3];
    int a[MAX_NODES], b[MAX_NODES];
    BYTE drivable[MAX_NODES]; /* per link: drawn only when set */
} Road;
/* g_model: the website's model from overlay-track.bin, the real road (its
   edges come from where cars drive). g_track: the game's AI track graph,
   drawn only as the AI's line: its node width is the AI's corridor, not the
   road's edge (game-internals.md). */
static Road g_track, g_model;
/* Per model link: the game link nearest its midpoint (-1: none within
   MODEL_LINK_RANGE), so the website's road is drawn only where the game's
   track is open, e.g. the route-change branch only once it is switched to. */
static short g_model_link[MAX_NODES];
/* g_roads: the reconstruction as a graph of the game's own nodes (node index
   = tile key), each node with its two edges from where cars drove on it, so
   roads side by side stay apart. g_road_link: the game link each road link
   is, -1 if the game has none (hidden while the game's graph is read). */
static int model_link_open(int l);
static Road g_roads;
static short g_road_link[MAX_NODES];
/* Whether the file's roads are this track's graph (the file is a
   Downtown reconstruction): set when the game graph is (re)read.
   On other tracks most links match nothing, and the map draws
   the game's own graph instead of Downtown fragments. */
static int g_roads_on_track;
static int road_link_open(int l) {
    int k = g_road_link[l];
    return !g_track.from_game || (k >= 0 && g_track.drivable[k]);
}
/* Whether a link of `road` is drawn: the road graph and the model only
   where the game's track is open there. */
static int link_shown(const Road *road, int l) {
    if (!road->drivable[l]) return 0;
    if (road == &g_roads) return road_link_open(l);
    if (road == &g_model) return model_link_open(l);
    return 1;
}
/* Per road link: its edges as smooth curves (SST4), g_curve_count[l] points
   from g_curve_start[l] in the pool; 0 points: straight from node to node. */
#define MAX_CURVE_POINTS 32768
static float g_curve_left[MAX_CURVE_POINTS][3], g_curve_right[MAX_CURVE_POINTS][3];
static int g_curve_start[MAX_NODES], g_curve_count[MAX_NODES];
#define MODEL_LINK_RANGE 30.0f
static int model_link_open(int l) {
    int k = g_model_link[l];
    return !g_track.from_game || k < 0 || g_track.drivable[k];
}
static float g_width_scale = 0.5f; /* node width +0x40 times this, each side */

/* Every solved tile of the reconstruction, by node index (place | extra << 8):
   joined along the game's open links they draw the tiles the website's roads
   do not cover (the extras: alternative lanes, the route change). */
static float g_tile[MAX_NODES][3];
static BYTE g_tile_ok[MAX_NODES];

/* Adds one polyline of (x, y, z, width) points to g_model as a road. */
static void add_model_line(const float (*pts)[4], int n, int closed) {
    int base = g_model.n;
    if (n < 2 || base + n > MAX_NODES) return;
    for (int i = 0; i < n; i++) {
        int prev = i > 0 ? i - 1 : (closed ? n - 1 : 0);
        int next = i < n - 1 ? i + 1 : (closed ? 0 : i);
        float dx = pts[next][0] - pts[prev][0], dz = pts[next][2] - pts[prev][2];
        float l = sqrtf(dx * dx + dz * dz);
        if (l < 1e-3f) l = 1;
        float half = pts[i][3] * 0.5f, px = -dz / l * half, pz = dx / l * half;
        const float *p = pts[i];
        float *c = g_model.centre[base + i], *lft = g_model.left[base + i], *rgt = g_model.right[base + i];
        c[0] = p[0], c[1] = p[1], c[2] = p[2];
        lft[0] = p[0] + px, lft[1] = p[1], lft[2] = p[2] + pz;
        rgt[0] = p[0] - px, rgt[1] = p[1], rgt[2] = p[2] - pz;
    }
    for (int i = 0; i < n - (closed ? 0 : 1) && g_model.links < MAX_NODES; i++) {
        g_model.a[g_model.links] = base + i;
        g_model.drivable[g_model.links] = 1;
        g_model.b[g_model.links++] = base + (i + 1) % n;
    }
    g_model.n = base + n;
}

static void load_track(void) {
    size_t size = 0, at = 8;
    BYTE *data = (BYTE *)load_file("overlay-track.bin", &size);
    DWORD lines = 0, tiles = 0;
    int v4 = data && size >= 8 && memcmp(data, "SST4", 4) == 0;
    int v3 = v4 || (data && size >= 8 && memcmp(data, "SST3", 4) == 0);
    if (!data || size < 8 || (!v3 && memcmp(data, "SST2", 4) != 0)) {
        say("no overlay-track.bin (SST2-SST4): the map shows the game's AI line and cars only");
        free(data);
        return;
    }
    memcpy(&lines, data + 4, 4);
    g_model.n = g_model.links = 0;
    for (DWORD k = 0; k < lines && at + 8 <= size; k++) {
        DWORD closed, n;
        memcpy(&closed, data + at, 4);
        memcpy(&n, data + at + 4, 4);
        at += 8;
        if (at + (size_t)n * 16 > size) break;
        add_model_line((const float (*)[4])(data + at), (int)n, closed != 0);
        at += (size_t)n * 16;
    }
    if (at + 4 <= size) memcpy(&tiles, data + at, 4), at += 4;
    memset(g_tile_ok, 0, sizeof g_tile_ok);
    int placed = 0;
    for (DWORD k = 0; k < tiles && at + 16 <= size; k++, at += 16) {
        DWORD node;
        memcpy(&node, data + at, 4);
        if (node >= MAX_NODES) continue;
        memcpy(g_tile[node], data + at + 4, 12);
        g_tile_ok[node] = 1;
        placed++;
    }
    DWORD road_nodes = 0, road_links = 0;
    memset(&g_roads, 0, sizeof g_roads);
    if (v3 && at + 4 <= size) memcpy(&road_nodes, data + at, 4), at += 4;
    for (DWORD k = 0; k < road_nodes && at + 28 <= size; k++, at += 28) {
        DWORD node;
        float e[6];
        memcpy(&node, data + at, 4);
        memcpy(e, data + at + 4, 24);
        if (node >= MAX_NODES) continue;
        memcpy(g_roads.left[node], e, 12);
        memcpy(g_roads.right[node], e + 3, 12);
        for (int c = 0; c < 3; c++) g_roads.centre[node][c] = (e[c] + e[c + 3]) * 0.5f;
        if ((int)node >= g_roads.n) g_roads.n = (int)node + 1;
    }
    if (v3 && at + 4 <= size) memcpy(&road_links, data + at, 4), at += 4;
    int pool = 0;
    for (DWORD k = 0; k < road_links && at + 8 <= size && g_roads.links < MAX_NODES; k++) {
        DWORD a, b, points = 0;
        memcpy(&a, data + at, 4);
        memcpy(&b, data + at + 4, 4);
        at += 8;
        if (v4) {
            if (at + 4 > size) break;
            memcpy(&points, data + at, 4);
            at += 4;
            if (at + (size_t)points * 24 > size) break;
        }
        const BYTE *curve = data + at;
        at += (size_t)points * 24;
        if (a >= MAX_NODES || b >= MAX_NODES) continue;
        int l = g_roads.links++;
        g_roads.a[l] = (int)a;
        g_roads.b[l] = (int)b;
        g_roads.drivable[l] = 1;
        g_curve_start[l] = pool;
        g_curve_count[l] = 0;
        if (points >= 2 && pool + (int)points <= MAX_CURVE_POINTS) {
            for (DWORD i = 0; i < points; i++) {
                memcpy(g_curve_left[pool + i], curve + 24 * i, 12);
                memcpy(g_curve_right[pool + i], curve + 24 * i + 12, 12);
            }
            g_curve_count[l] = (int)points;
            pool += (int)points;
        }
    }
    free(data);
    say("track file: %lu roads, %d points, %d tiles, road graph %d links, %d curve points", (unsigned long)lines,
        g_model.n, placed, g_roads.links, pool);
}

/* SSAITrack: statics hold the node array (vtable, data, index; 12 bytes each)
   and the link array (same shape, data starts with its two node objects).
   Node data: orientation quaternion +0x00 (z along the track), position
   +0x10, width +0x40. Link data +0xCC points to its section's entry
   (vtable 0xC64E58, data); section data +0x30 points to a state block whose
   first float is 1.0 while the section is open and 0.0 while it is closed
   (route changes not taken, alternative paths). */
#define TRACK_LINKS 0x00D7083Cu
#define TRACK_NODES 0x00D70840u
#define NODE_VTABLE 0x00C64E3Cu
#define LINK_VTABLE 0x00C64E14u

/* Logs each section's open state when it is first seen and whenever it
   changes, with its first link, so a route change shows in overlay.log. */
static DWORD g_sections_seen[64];
static int g_sections_count;
static void note_section(DWORD section, int from, int to, int open) {
    DWORD *seen = g_sections_seen;
    static BYTE state[64];
    int count = g_sections_count;
    if (!section) return;
    for (int i = 0; i < count; i++)
        if (seen[i] == section) {
            if (state[i] != open) say("track section %d (from link %d->%d) is now %s", i, from, to, open ? "OPEN" : "closed");
            state[i] = (BYTE)open;
            return;
        }
    if (count < 64) {
        if (!open) say("track section %d (from link %d->%d) is closed", count, from, to);
        seen[count] = section;
        state[count] = (BYTE)open;
        g_sections_count = count + 1;
    }
}

static void read_track_graph(void) {
    DWORD nodes = word(TRACK_NODES), links = word(TRACK_LINKS);
    if (!nodes || !links) return;
    static DWORD last_nodes;
    int new_graph = nodes != last_nodes;
    if (new_graph) g_sections_count = 0; /* a new race: number its sections afresh */
    last_nodes = nodes;
    int n = 0, m = 0;
    for (; n < MAX_NODES; n++) {
        DWORD node = nodes + 12 * n, data;
        float q[4], p[3], width;
        if (word(node) != NODE_VTABLE || word(node + 8) != (DWORD)n) break;
        data = word(node + 4);
        if (!peek(data, q, 16) || !peek(data + 0x10, p, 12) || !peek(data + 0x40, &width, 4)) break;
        /* the node's x axis: q * (1, 0, 0) */
        float ax = 1 - 2 * (q[1] * q[1] + q[2] * q[2]);
        float ay = 2 * (q[0] * q[1] + q[3] * q[2]);
        float az = 2 * (q[0] * q[2] - q[3] * q[1]);
        float half = width * g_width_scale;
        memcpy(g_track.centre[n], p, sizeof p);
        g_track.left[n][0] = p[0] + ax * half;
        g_track.left[n][1] = p[1] + ay * half;
        g_track.left[n][2] = p[2] + az * half;
        g_track.right[n][0] = p[0] - ax * half;
        g_track.right[n][1] = p[1] - ay * half;
        g_track.right[n][2] = p[2] - az * half;
    }
    if (n < 2) return;
    for (int i = 0; i < MAX_NODES; i++) {
        DWORD link = links + 12 * i, data = word(link + 4);
        if (word(link) != LINK_VTABLE || word(link + 8) != (DWORD)i || !data) break;
        DWORD from = word(data), to = word(data + 4);
        if (from < nodes || to < nodes) continue;
        DWORD fa = (from - nodes) / 12, ta = (to - nodes) / 12;
        if (fa >= (DWORD)n || ta >= (DWORD)n) continue;
        DWORD section = word(data + 0xCC), state = section ? word(word(section + 4) + 0x30) : 0;
        float open = 1.0f;
        if (state) peek(state, &open, 4);
        note_section(section, (int)fa, (int)ta, open != 0.0f);
        g_track.a[m] = (int)fa;
        g_track.drivable[m] = open != 0.0f;
        g_track.b[m++] = (int)ta;
    }
    if (m == 0) return;
    /* An open section reached only through a closed one (the rest of a route
       change) is not drivable either: keep only links whose start has a
       drivable way in and whose end has a drivable way out. */
    static BYTE in[MAX_NODES], out[MAX_NODES];
    for (int changed = 1; changed;) {
        changed = 0;
        memset(in, 0, sizeof in);
        memset(out, 0, sizeof out);
        for (int l = 0; l < m; l++)
            if (g_track.drivable[l]) in[g_track.b[l]] = out[g_track.a[l]] = 1;
        for (int l = 0; l < m; l++)
            if (g_track.drivable[l] && (!in[g_track.a[l]] || !out[g_track.b[l]])) {
                g_track.drivable[l] = 0;
                changed = 1;
            }
    }
    static int last_drivable = -1;
    int drivable = 0;
    for (int l = 0; l < m; l++) drivable += g_track.drivable[l];
    if (!g_track.from_game || g_track.n != n || g_track.links != m || drivable != last_drivable)
        say("track graph from the game: %d nodes, %d links, %d drivable", n, m, drivable);
    last_drivable = drivable;
    int remap = new_graph || g_track.n != n || g_track.links != m || !g_track.from_game;
    g_track.n = n;
    g_track.links = m;
    g_track.from_game = 1;
    if (remap) {
        int matched = 0;
        for (int l = 0; l < g_roads.links; l++) {
            g_road_link[l] = -1;
            for (int k = 0; k < m && g_road_link[l] < 0; k++)
                if (g_track.a[k] == g_roads.a[l] && g_track.b[k] == g_roads.b[l]) g_road_link[l] = (short)k;
            for (int k = 0; k < m && g_road_link[l] < 0; k++) /* driven the other way */
                if (g_track.a[k] == g_roads.b[l] && g_track.b[k] == g_roads.a[l]) g_road_link[l] = (short)k;
            if (g_road_link[l] >= 0) matched++;
        }
        int on_track = g_roads.links && matched * 2 > g_roads.links;
        if (on_track != g_roads_on_track || g_roads.links == 0)
            say("model roads %s this track (%d/%d links matched)", on_track ? "match" : "do not match",
                matched, g_roads.links);
        g_roads_on_track = on_track;
    }
    if (remap)
        for (int l = 0; l < g_model.links; l++) {
            const float *a = g_model.centre[g_model.a[l]], *b = g_model.centre[g_model.b[l]];
            float mx = (a[0] + b[0]) * 0.5f, mz = (a[2] + b[2]) * 0.5f, best = MODEL_LINK_RANGE;
            g_model_link[l] = -1;
            for (int k = 0; k < m; k++) {
                const float *p = g_track.centre[g_track.a[k]], *q = g_track.centre[g_track.b[k]];
                float dx = q[0] - p[0], dz = q[2] - p[2], len2 = dx * dx + dz * dz;
                float t = len2 > 0 ? clampf(((mx - p[0]) * dx + (mz - p[2]) * dz) / len2, 0, 1) : 0;
                float ex = mx - p[0] - t * dx, ez = mz - p[2] - t * dz, d = sqrtf(ex * ex + ez * ez);
                if (d < best) best = d, g_model_link[l] = (short)k;
            }
        }

}

/* ---- The map's virtual camera ------------------------------------------- */

#define NEAR_Z 0.3f
typedef struct {
    float eye[3], right[3], up[3], dir[3];
    float f, cx, cy, far_z;
} View;

static void to_view(const View *v, const float *p, float *o) {
    float r[3] = {p[0] - v->eye[0], p[1] - v->eye[1], p[2] - v->eye[2]};
    o[0] = dot3(r, v->right);
    o[1] = dot3(r, v->up);
    o[2] = dot3(r, v->dir);
}

static void to_screen(const View *v, const float *o, float *xy) {
    xy[0] = v->cx + o[0] / o[2] * v->f;
    xy[1] = v->cy - o[1] / o[2] * v->f;
}

static DWORD fade(const View *v, DWORD c, float depth) {
    float k = clampf((v->far_z - depth) / (v->far_z * 0.35f), 0.0f, 1.0f);
    return (c & 0x00FFFFFF) | ((DWORD)((c >> 24) * k) << 24);
}

static void world_line(const View *v, const float *p, const float *q, float width, DWORD c) {
    float a[3], b[3];
    to_view(v, p, a);
    to_view(v, q, b);
    if ((a[2] < NEAR_Z && b[2] < NEAR_Z) || (a[2] > v->far_z && b[2] > v->far_z)) return;
    if (a[2] < NEAR_Z || b[2] < NEAR_Z) {
        float *in = a[2] < NEAR_Z ? a : b, *out = a[2] < NEAR_Z ? b : a;
        float t = (NEAR_Z - in[2]) / (out[2] - in[2]);
        for (int k = 0; k < 3; k++) in[k] += (out[k] - in[k]) * t;
    }
    float s0[2], s1[2];
    to_screen(v, a, s0);
    to_screen(v, b, s1);
    line(g_world_layer, s0[0], s0[1], s1[0], s1[1], width, fade(v, c, a[2] < b[2] ? a[2] : b[2]));
}

/* A convex polygon, clipped at the near plane, drawn as a fan. */
static void world_poly(const View *v, const float *const *p, int count, DWORD c) {
    float in[8][3], out[12][3];
    int n = 0, far_count = 0;
    for (int i = 0; i < count && i < 8; i++) {
        to_view(v, p[i], in[i]);
        far_count += in[i][2] > v->far_z;
    }
    if (far_count == count) return;
    float nearest = 1e9f;
    for (int i = 0; i < count; i++) {
        const float *a = in[i], *b = in[(i + 1) % count];
        int a_in = a[2] >= NEAR_Z, b_in = b[2] >= NEAR_Z;
        if (a_in) memcpy(out[n++], a, sizeof out[0]);
        if (a_in != b_in) {
            float t = (NEAR_Z - a[2]) / (b[2] - a[2]);
            for (int k = 0; k < 3; k++) out[n][k] = a[k] + (b[k] - a[k]) * t;
            n++;
        }
    }
    if (n < 3) return;
    float xy[12][2];
    for (int i = 0; i < n; i++) {
        if (out[i][2] < nearest) nearest = out[i][2];
        to_screen(v, out[i], xy[i]);
    }
    c = fade(v, c, nearest);
    for (int i = 1; i + 1 < n; i++)
        tri(g_world_layer, xy[0][0], xy[0][1], xy[i][0], xy[i][1], xy[i + 1][0], xy[i + 1][1], c);
}

static void world_quad(const View *v, const float *p0, const float *p1, const float *p2,
                       const float *p3, DWORD c) {
    const float *p[4] = {p0, p1, p2, p3};
    world_poly(v, p, 4, c);
}

/* How the camera's two angles (+0x470, +0x474) become the field of view. */
static int g_fov_mode = 1; /* checked: angle 1 is the vertical field of view */
static const char *const g_fov_names[] = {
    "vfov = angle 2", "vfov = angle 1", "hfov = angle 1", "hfov = angle 2"};

/* The game camera's own projection, into a w x h rectangle at (x, y). */
static void camera_view(View *v, float cam[4][4], float x, float y, float w, float h) {
    for (int k = 0; k < 3; k++) {
        v->eye[k] = cam[0][k];
        v->right[k] = -cam[1][k];
        v->up[k] = cam[2][k];
        v->dir[k] = cam[3][k];
    }
    float a1 = g_cam_angles[0], a2 = g_cam_angles[1];
    if (!(a1 > 0.1f && a1 < 3.0f)) a1 = 1.221f;
    if (!(a2 > 0.1f && a2 < 3.0f)) a2 = 0.916f;
    switch (g_fov_mode) {
    case 0: v->f = h * 0.5f / tanf(a2 * 0.5f); break;
    case 1: v->f = h * 0.5f / tanf(a1 * 0.5f); break;
    case 2: v->f = w * 0.5f / tanf(a1 * 0.5f); break;
    default: v->f = w * 0.5f / tanf(a2 * 0.5f); break;
    }
    v->cx = x + w * 0.5f;
    v->cy = y + h * 0.5f;
    v->far_z = 1000.0f;
}

/* ---- Overlay state ----------------------------------------------------- */

/* g_visible: the HUD (F8). g_debug: the full-screen projection, the AI line,
   other cars, your trail and the input readouts (F10). */
static int g_visible = 1, g_debug = 0;
/* Speed in mph instead of km/h (F7; kept in overlay.ini as units = mph). */
static int g_mph;
static float g_lead = 0.033f; /* seconds; see read_settings */

#define TRAIL 1500
static struct {
    float pos[3];
    int drifting;
} g_trail[TRAIL];
static int g_trail_head, g_trail_count;

#define HISTORY 200 /* 10 s at 20 Hz */
static struct {
    float kmh;
    int drifting;
} g_history[HISTORY];
static int g_history_head, g_history_count;
static ULONGLONG g_history_time;

static void remember(const Car *you) {
    if (g_trail_count) {
        float *last = g_trail[(g_trail_head + TRAIL - 1) % TRAIL].pos;
        float d[3] = {you->pos[0] - last[0], you->pos[1] - last[1], you->pos[2] - last[2]};
        float gap = len3(d);
        if (gap > 60.0f) g_trail_count = 0; /* respawn or new race */
        else if (gap < 1.5f) goto history;
    }
    memcpy(g_trail[g_trail_head].pos, you->pos, sizeof you->pos);
    g_trail[g_trail_head].drifting = you->drifting;
    g_trail_head = (g_trail_head + 1) % TRAIL;
    if (g_trail_count < TRAIL) g_trail_count++;
history: {
    ULONGLONG now = GetTickCount64();
    if (now - g_history_time < 50) return;
    g_history_time = now;
    g_history[g_history_head].kmh = len3(you->vel) * 3.6f;
    g_history[g_history_head].drifting = you->drifting;
    g_history_head = (g_history_head + 1) % HISTORY;
    if (g_history_count < HISTORY) g_history_count++;
}
}

static float drift_angle(const Car *c) { /* degrees, positive: nose right of travel */
    if (len3(c->vel) < 3.0f) return 0.0f;
    return atan2f(dot3(c->vel, c->rot[0]), dot3(c->vel, c->rot[2])) * 57.29578f;
}

/* ---- Building the frame ------------------------------------------------ */

static void draw_world(const View *v, float ui, const Car *cars, int count, const Car *you);
static void label(float x, float y, float ui, DWORD c, const char *s);

/* Corner i of a car's box: bit 0 picks x (along row 0, left), bit 1 y (up),
   bit 2 z (along row 2, the nose); 0 the minimum, 1 the maximum. */
static void box_corner(const Car *c, int i, float *o) {
    float x = i & 1 ? c->box_max[0] : c->box_min[0];
    float y = i & 2 ? c->box_max[1] : c->box_min[1];
    float z = i & 4 ? c->box_max[2] : c->box_min[2];
    for (int k = 0; k < 3; k++) o[k] = c->pos[k] + c->rot[0][k] * x + c->rot[1][k] * y + c->rot[2][k] * z;
}

static void world_box(const View *v, const Car *c, float width, DWORD colour, DWORD nose) {
    float p[8][3];
    for (int i = 0; i < 8; i++) box_corner(c, i, p[i]);
    for (int i = 0; i < 8; i++)
        for (int bit = 1; bit < 8; bit <<= 1)
            if (!(i & bit)) /* front edges (z max on both ends) in the nose colour */
                world_line(v, p[i], p[i | bit], width, (i & 4) && bit != 4 ? nose : colour);
}

/* The road's surface and edges, each link along its curve when it has one.
   outline: edges first, then an opaque surface over them, so where links
   overlap (junctions, node chains side by side) the edges inside the road
   are covered and only its outline shows; give twice the visible width. */
static void draw_road(const View *v, DWORD fill, DWORD edge, float width, int outline) {
    /* The file's roads only where they are this track's graph;
       elsewhere (a track with no reconstruction yet) the game's
       own graph. Before the game graph is read, the file stands in. */
    const Road *road = &g_track;
    if (g_track.from_game) {
        if (g_roads_on_track && g_roads.links) road = &g_roads;
    } else if (g_roads.links) road = &g_roads;
    else if (g_model.links) road = &g_model;
    for (int step = 0; step < 2; step++) {
        int pass = outline ? 1 - step : step;
        for (int l = 0; l < road->links; l++) {
            if (!link_shown(road, l)) continue;
            int i = road->a[l], j = road->b[l];
            if (road == &g_roads && g_curve_count[l] >= 2) {
                const int s0 = g_curve_start[l];
                for (int k = s0; k + 1 < s0 + g_curve_count[l]; k++) {
                    if (pass == 0)
                        world_quad(v, g_curve_left[k], g_curve_left[k + 1], g_curve_right[k + 1], g_curve_right[k],
                                   fill);
                    else {
                        world_line(v, g_curve_left[k], g_curve_left[k + 1], width, edge);
                        world_line(v, g_curve_right[k], g_curve_right[k + 1], width, edge);
                    }
                }
            } else if (pass == 0) {
                world_quad(v, road->left[i], road->left[j], road->right[j], road->right[i], fill);
            } else {
                world_line(v, road->left[i], road->left[j], width, edge);
                world_line(v, road->right[i], road->right[j], width, edge);
            }
        }
    }
}

/* ---- Map: a zoomed-out chase view of the road around you --------------- */

static const float g_zooms[] = {60.0f, 150.0f, 300.0f, 600.0f, 1200.0f}; /* metres of road in view */
static int g_zoom = 2;
static float g_map_heading[2];
static int g_map_heading_ok;

static void build_map(float px, float py, float pw, float ph, float ui, const Car *cars, int count,
                      const Car *you, const float *cam_fwd, const float *cam_right) {
    /* No panel: just the road, floating over the game, faded at its sides
       (draw_map_offscreen) */
    g_map_rect.left = (LONG)px;
    g_map_rect.top = (LONG)py;
    g_map_rect.right = (LONG)(px + pw);
    g_map_rect.bottom = (LONG)(py + ph);
    if (!you) return;

    /* Heading: the game camera's forward when we have it (so the
       map rotates with the view in rotated cameras), else the
       car's nose. Flattened, normalised, then smoothed so the
       view swings rather than snaps. */
    float nx = you->rot[2][0], nz = you->rot[2][2];
    if (cam_fwd) {
        float fx = cam_fwd[0], fz = cam_fwd[2];
        if (sqrtf(fx * fx + fz * fz) > 1e-3f) nx = fx, nz = fz;
    }
    float nl = sqrtf(nx * nx + nz * nz);
    if (nl < 1e-3f) return;
    nx /= nl, nz /= nl;
    if (!g_map_heading_ok) {
        g_map_heading[0] = nx, g_map_heading[1] = nz;
        g_map_heading_ok = 1;
    } else if (nx * g_map_heading[0] + nz * g_map_heading[1] < 0.5f) {
        /* Camera flip: snap instead of swinging the long way
           through a near-zero heading, which displaced the map
           markers for seconds after a camera change. */
        g_map_heading[0] = nx, g_map_heading[1] = nz;
    } else {
        g_map_heading[0] += (nx - g_map_heading[0]) * 0.06f;
        g_map_heading[1] += (nz - g_map_heading[1]) * 0.06f;
        float l = sqrtf(g_map_heading[0] * g_map_heading[0] + g_map_heading[1] * g_map_heading[1]);
        if (l < 1e-3f) g_map_heading[0] = nx, g_map_heading[1] = nz, l = 1;
        g_map_heading[0] /= l, g_map_heading[1] /= l;
    }
    float h[3] = {g_map_heading[0], 0, g_map_heading[1]};
    /* Left of the heading: the camera's left when heading came
       from the camera, else the side the car's own left (row 0)
       is on. (v.right below is -left.) */
    float left[3] = {h[2], 0, -h[0]};
    if (cam_fwd && cam_right) {
        float rx = cam_right[0], rz = cam_right[2], rl = sqrtf(rx * rx + rz * rz);
        if (rl > 1e-3f) left[0] = -rx / rl, left[2] = -rz / rl;
    } else if (left[0] * you->rot[0][0] + left[2] * you->rot[0][2] < 0) {
        left[0] = -left[0], left[2] = -left[2];
    }

    float span = g_zooms[g_zoom], back = span * 0.55f, height = span * 0.42f, ahead = span * 0.3f;
    View v;
    float target[3];
    for (int k = 0; k < 3; k++) {
        v.eye[k] = you->pos[k] - h[k] * back;
        target[k] = you->pos[k] + h[k] * ahead;
    }
    v.eye[1] += height;
    float d[3] = {target[0] - v.eye[0], target[1] - v.eye[1], target[2] - v.eye[2]}, dl = len3(d);
    for (int k = 0; k < 3; k++) v.dir[k] = d[k] / dl, v.right[k] = -left[k];
    float up[3] = {-v.dir[0] * v.dir[1], 1 - v.dir[1] * v.dir[1], -v.dir[2] * v.dir[1]}, ul = len3(up);
    for (int k = 0; k < 3; k++) v.up[k] = up[k] / ul;
    v.f = ph * 0.5f / tanf(0.42f);
    v.cx = px + pw * 0.5f;
    v.cy = py + ph * 0.5f;
    v.far_z = span * 4.0f;
    g_world_layer = L_MAP;

    draw_road(&v, COL(30, 50, 70, 255), COL(47, 211, 245, 230), 4 * ui, 1);

    if (g_debug) {
        /* The AI's line through the drivable sections */
        if (g_track.from_game)
            for (int l = 0; l < g_track.links; l++)
                if (g_track.drivable[l])
                    world_line(&v, g_track.centre[g_track.a[l]], g_track.centre[g_track.b[l]], 1.5f * ui,
                               COL(255, 255, 255, 140));
        /* Your trail, orange where the game flagged a drift */
        for (int i = 1; i < g_trail_count; i++) {
            int a = (g_trail_head + TRAIL - g_trail_count + i - 1) % TRAIL, b = (a + 1) % TRAIL;
            world_line(&v, g_trail[a].pos, g_trail[b].pos, 2.5f * ui,
                       g_trail[b].drifting ? COL(251, 146, 60, 255) : COL(226, 232, 240, 180));
        }
    }

    /* Other cars: grey AI, pink players; names only in debug */
    g_label_bounds = g_map_rect;
    for (int i = 0; i < count; i++) {
        const Car *c = &cars[i];
        if (c == you) continue;
        float o[3], s2[2];
        to_view(&v, c->pos, o);
        if (o[2] < NEAR_Z || o[2] > v.far_z) continue;
        to_screen(&v, o, s2);
        DWORD colour = c->ai ? COL(156, 163, 175, 255) : COL(244, 114, 182, 255);
        float r = 6 * ui, xy[8] = {s2[0], s2[1] - r, s2[0] + r, s2[1], s2[0], s2[1] + r, s2[0] - r, s2[1]};
        quad(L_MAP, xy, colour);
        if (g_debug) label(s2[0], s2[1] - r - 20 * ui, ui, colour, c->name);
    }

    /* You: a chevron on the road, pointing along your nose */
    float L = span * 0.035f, tip[3], bl[3], br[3], notch[3];
    if (L < 3) L = 3;
    for (int k = 0; k < 3; k++) {
        float nose = you->rot[2][k];
        tip[k] = you->pos[k] + nose * L;
        bl[k] = you->pos[k] - nose * L * 0.7f + left[k] * L * 0.75f;
        br[k] = you->pos[k] - nose * L * 0.7f - left[k] * L * 0.75f;
        notch[k] = you->pos[k] - nose * L * 0.3f;
    }
    DWORD me = you->drifting ? C_DRIFT : C_WHITE;
    const float *t1[3] = {tip, bl, notch}, *t2[3] = {tip, notch, br};
    world_poly(&v, t1, 3, me);
    world_poly(&v, t2, 3, me);

    if (g_debug) {
        char buf[64];
        snprintf(buf, sizeof buf, "%.0f m (F9)   %s (F11)", span, g_fov_names[g_fov_mode]);
        text(px + 10 * ui, py + 8 * ui, 20 * ui, C_DIM, buf);
    }
}

/* Text is not clipped by the scissor, so labels outside the view are skipped. */
static void label(float x, float y, float ui, DWORD c, const char *s) {
    float size = 20 * ui, w = text_width(size, s);
    x -= w * 0.5f;
    if (x < g_label_bounds.left || x + w > g_label_bounds.right || y < g_label_bounds.top ||
        y + size > g_label_bounds.bottom)
        return;
    rect(L_FG, x - 4 * ui, y, w + 8 * ui, size, COL(6, 14, 26, 140));
    text(x, y, size, c, s);
}


static void draw_world(const View *pv, float ui, const Car *cars, int count, const Car *you) {
    const View v = *pv;
    /* Track ribbon */
    draw_road(&v, COL(75, 85, 99, 45), COL(34, 211, 238, 220), 3 * ui, 0);
    /* The reconstructed tiles joined along the game's open links */
    if (g_track.from_game)
        for (int l = 0; l < g_track.links; l++) {
            int i = g_track.a[l], j = g_track.b[l];
            if (g_track.drivable[l] && g_tile_ok[i] && g_tile_ok[j])
                world_line(&v, g_tile[i], g_tile[j], 2.5f * ui, COL(47, 211, 245, 140));
        }
    /* The AI's line through the drivable sections */
    if (g_track.from_game)
        for (int l = 0; l < g_track.links; l++)
            if (g_track.drivable[l])
                world_line(&v, g_track.centre[g_track.a[l]], g_track.centre[g_track.b[l]], 1.5f * ui, COL(255, 255, 255, 130));

    /* Your trail, orange where the game flagged a drift */
    for (int i = 1; i < g_trail_count; i++) {
        int a = (g_trail_head + TRAIL - g_trail_count + i - 1) % TRAIL, b = (a + 1) % TRAIL;
        DWORD c = g_trail[b].drifting ? COL(251, 146, 60, 255) : COL(226, 232, 240, 160);
        world_line(&v, g_trail[a].pos, g_trail[b].pos, 2.5f * ui, c);
    }

    /* Other cars */
    for (int i = 0; i < count; i++) {
        const Car *c = &cars[i];
        if (c == you) continue;
        float o[3], s[2];
        to_view(&v, c->pos, o);
        if (o[2] < NEAR_Z || o[2] > v.far_z) continue;
        to_screen(&v, o, s);
        DWORD colour = c->ai ? COL(156, 163, 175, 255) : COL(244, 114, 182, 255);
        float r = 6 * ui;
        if (c->has_box) {
            world_box(&v, c, 2 * ui, colour, COL(34, 197, 94, 255));
            float top[3] = {c->pos[0] + c->rot[1][0] * c->box_max[1], c->pos[1] + c->rot[1][1] * c->box_max[1],
                            c->pos[2] + c->rot[1][2] * c->box_max[1]};
            to_view(&v, top, o);
            if (o[2] > NEAR_Z) to_screen(&v, o, s);
        } else {
            float xy[8] = {s[0], s[1] - r, s[0] + r, s[1], s[0], s[1] + r, s[0] - r, s[1]};
            quad(g_world_layer, xy, colour);
        }
        label(s[0], s[1] - r - 20 * ui, ui, colour, c->name);
    }

    /* You: your car's box */
    if (you->has_box)
        world_box(&v, you, 2 * ui, you->drifting ? COL(251, 146, 60, 255) : COL(255, 255, 255, 230),
                  COL(34, 197, 94, 255));
    float o[3], s[2];
    to_view(&v, you->pos, o);
    if (o[2] > NEAR_Z) {
        to_screen(&v, o, s);
        label(s[0], s[1] + 10 * ui, ui, COL(255, 255, 255, 255), you->name);
    }
}

static const char *ordinal(int n) {
    static char buf[8];
    const char *suffix = n % 10 == 1 && n % 100 != 11 ? "ST" : n % 10 == 2 && n % 100 != 12 ? "ND"
                       : n % 10 == 3 && n % 100 != 13 ? "RD" : "TH";
    snprintf(buf, sizeof buf, "%d%s", n, suffix);
    return buf;
}

/* Top left: lap, race time, live standings and a progress bar. */
static void build_standings(float px, float py, float ui, const Car *cars, int count,
                            const Car *you) {
    Progress progress[16];
    int n = read_progress(progress, 16);
    if (n == 0 || !you) return;
    int order[16], m = 0;
    float total[16];
    for (int i = 0; i < n; i++) {
        if (progress[i].laps < 0 || progress[i].lap_length <= 0) continue;
        total[i] = progress[i].laps * progress[i].lap_length + progress[i].distance;
        order[m++] = i;
    }
    if (m == 0) return;
    for (int a = 1; a < m; a++) /* insertion sort, furthest first */
        for (int b = a; b > 0 && total[order[b]] > total[order[b - 1]]; b--) {
            int t = order[b];
            order[b] = order[b - 1];
            order[b - 1] = t;
        }

    float pw = 400 * ui, line_h = 28 * ui, pad = 12 * ui;
    float ph = pad * 2 + 46 * ui + 30 * ui + m * line_h;
    panel(px, py, pw, ph, ui);
    const Progress *mine = you->slot < n ? &progress[you->slot] : NULL;
    char buf[96];
    float x = px + pad, y = py + pad;
    if (mine && mine->laps >= 0) {
        int lap = mine->laps + 1;
        if (mine->total_laps > 0 && lap > mine->total_laps) lap = mine->total_laps;
        float after = text(x, y, 40 * ui, C_ACCENT, "LAP ");
        snprintf(buf, sizeof buf, "%d", lap);
        after = text(after, y, 40 * ui, C_WHITE, buf);
        snprintf(buf, sizeof buf, "/%d", mine->total_laps);
        text(after, y, 40 * ui, C_LABEL, buf);
        int t = (int)(mine->time * 100.0f);
        snprintf(buf, sizeof buf, "%d:%02d.%02d", t / 6000, t / 100 % 60, t % 100);
        text(px + pw - pad - text_width(30 * ui, buf), y + 8 * ui, 30 * ui, C_WHITE, buf);
    }
    y += 48 * ui;

    /* Progress along the lap: every car on one bar, you on top. */
    float bx = x, bw = pw - 2 * pad, by = y + 8 * ui;
    rect(L_FG, bx, by, bw, 5 * ui, C_TRACK);
    for (int pass = 0; pass < 2; pass++)
        for (int k = 0; k < m; k++) {
            int i = order[k], is_you = i == you->slot;
            if (is_you != pass) continue;
            float f = fmodf(progress[i].distance, progress[i].lap_length) / progress[i].lap_length;
            float cx = bx + clampf(f, 0, 1) * bw, r = (is_you ? 9 : 6) * ui, cy = by + 2.5f * ui;
            const Car *c = NULL;
            for (int j = 0; j < count; j++)
                if (cars[j].slot == i) c = &cars[j];
            DWORD colour = is_you ? C_ACCENT : c && !c->ai ? COL(244, 114, 182, 255) : C_LABEL;
            float xy[8] = {cx, cy - r, cx + r, cy, cx, cy + r, cx - r, cy};
            quad(L_FG, xy, colour);
        }
    y += 30 * ui;

    /* Standings: place, name, gap to the leader */
    for (int k = 0; k < m; k++) {
        int i = order[k], is_you = i == you->slot;
        const Car *c = NULL;
        for (int j = 0; j < count; j++)
            if (cars[j].slot == i) c = &cars[j];
        DWORD colour = is_you ? C_WHITE : c && !c->ai ? COL(244, 114, 182, 255) : C_LABEL;
        if (is_you) rect(L_FG, px + 4 * ui, y - 1 * ui, pw - 8 * ui, line_h, COL(47, 211, 245, 45));
        snprintf(buf, sizeof buf, "%d", k + 1);
        text(x, y, 26 * ui, is_you ? C_RED : C_WHITE, buf);
        float after = text(x + text_width(26 * ui, buf), y + 5 * ui, 16 * ui, is_you ? C_RED : C_DIM,
                           ordinal(k + 1) + strlen(buf));
        (void)after;
        text(x + 52 * ui, y, 26 * ui, colour, c && c->name[0] ? c->name : "?");
        if (k > 0) {
            float gap = total[order[0]] - total[i];
            if (gap >= progress[i].lap_length)
                snprintf(buf, sizeof buf, "+%d LAP%s", (int)(gap / progress[i].lap_length),
                         gap >= 2 * progress[i].lap_length ? "S" : "");
            else
                snprintf(buf, sizeof buf, "+%.0f m", gap);
            text(px + pw - pad - text_width(22 * ui, buf), y + 3 * ui, 22 * ui, colour, buf);
        }
        y += line_h;
    }
}

static void bar(float x, float y, float w, float ui, const char *label, float value, DWORD c,
                int centred) {
    text(x, y, 20 * ui, C_LABEL, label);
    float by = y + 23 * ui, bh = 8 * ui;
    rect(L_FG, x, by, w, bh, C_TRACK);
    if (!isfinite(value)) return;
    if (centred) {
        float mid = x + w * 0.5f, end = mid + clampf(value, -1, 1) * w * 0.5f;
        rect(L_FG, end < mid ? end : mid, by, fabsf(end - mid), bh, c);
        rect(L_FG, mid - 1 * ui, by - 2 * ui, 2 * ui, bh + 4 * ui, C_DIM);
    } else {
        rect(L_FG, x, by, clampf(value, 0, 1) * w, bh, c);
    }
}

/* Bottom right: a rev gauge in the style of the game's power bar: thick
   glowing cyan segments on an arc, a thin offset frame, notches without
   numbers, red past the red line and red stripes that light at the shift
   point; the gear and speed in its middle. */
#define C_SEG COL(47, 211, 245, 235)
#define C_SEG_HI COL(190, 248, 255, 255)
#define C_SEG_OFF COL(47, 211, 245, 38)
#define C_RED_ON COL(244, 63, 70, 240)
#define C_RED_OFF COL(244, 63, 70, 45)

/* Shapes with rounded corners: the shape inset by r, drawn again shifted
   by r in 16 directions (a disc swept around it). The colour must be opaque,
   or the copies show where they overlap. */
static const float g_ring16[16][2] = {
    {1, 0}, {0.924f, 0.383f}, {0.707f, 0.707f}, {0.383f, 0.924f}, {0, 1}, {-0.383f, 0.924f},
    {-0.707f, 0.707f}, {-0.924f, 0.383f}, {-1, 0}, {-0.924f, -0.383f}, {-0.707f, -0.707f},
    {-0.383f, -0.924f}, {0, -1}, {0.383f, -0.924f}, {0.707f, -0.707f}, {0.924f, -0.383f}};

/* A convex quad (xy: 4 corners in order) with its edges moved in by r. */
static void inset_quad(const float *xy, float r, float *out) {
    float area = 0;
    for (int i = 0; i < 4; i++) {
        int j = (i + 1) % 4;
        area += xy[2 * i] * xy[2 * j + 1] - xy[2 * j] * xy[2 * i + 1];
    }
    float sign = area > 0 ? 1.0f : -1.0f;
    float px[4], py[4], dx[4], dy[4]; /* each edge, moved in */
    for (int i = 0; i < 4; i++) {
        int j = (i + 1) % 4;
        float ex = xy[2 * j] - xy[2 * i], ey = xy[2 * j + 1] - xy[2 * i + 1], l = sqrtf(ex * ex + ey * ey);
        if (l < 1e-4f) l = 1e-4f;
        float nx = -ey / l * sign, ny = ex / l * sign; /* inward normal */
        px[i] = xy[2 * i] + nx * r, py[i] = xy[2 * i + 1] + ny * r, dx[i] = ex, dy[i] = ey;
    }
    for (int i = 0; i < 4; i++) { /* corner i: edges i-1 and i meet */
        int h = (i + 3) % 4;
        float den = dx[h] * dy[i] - dy[h] * dx[i];
        float t = fabsf(den) < 1e-6f ? 0 : ((px[i] - px[h]) * dy[i] - (py[i] - py[h]) * dx[i]) / den;
        out[2 * i] = px[h] + dx[h] * t, out[2 * i + 1] = py[h] + dy[h] * t;
    }
}

static void rounded_quad(int layer, const float *xy, float r, DWORD c) {
    float in[8], moved[8];
    inset_quad(xy, r, in);
    quad(layer, in, c);
    for (int k = 0; k < 16; k++) {
        for (int q = 0; q < 4; q++)
            moved[2 * q] = in[2 * q] + g_ring16[k][0] * r, moved[2 * q + 1] = in[2 * q + 1] + g_ring16[k][1] * r;
        quad(layer, moved, c);
    }
}

/* One zone of the gauge, a0 to a1, lit up to a_lit: radial stripes with
   rounded corners, pointing at the centre, glowing where lit; a faint dot in
   each empty stripe's place. */
static void gauge_zone(float cx, float cy, float r0, float r1, float a0, float a1, float a_lit, DWORD body,
                       DWORD glow, DWORD dots, float ui) {
    float rr = 3 * ui, rm = (r0 + r1) * 0.5f;
    const float w = 13 * ui / rm, pitch = 22 * ui / rm, slant = 0;
    int stripes = (int)((a1 - a0 - w - slant) / pitch) + 1;
    for (int k = 0; k < stripes; k++) {
        float s0 = a0 + pitch * k, s1 = s0 + w;
        if (s1 + slant <= a_lit) {
            /* inner edge s0..s1, outer edge shifted on by the slant */
            float xy[8] = {cx + cosf(s0) * r0, cy + sinf(s0) * r0, cx + cosf(s0 + slant) * r1, cy + sinf(s0 + slant) * r1,
                           cx + cosf(s1 + slant) * r1, cy + sinf(s1 + slant) * r1, cx + cosf(s1) * r0, cy + sinf(s1) * r0};
            float mx = (xy[0] + xy[2] + xy[4] + xy[6]) / 4, my = (xy[1] + xy[3] + xy[5] + xy[7]) / 4, halo[8];
            for (int q = 0; q < 8; q += 2)
                halo[q] = mx + (xy[q] - mx) * 1.6f, halo[q + 1] = my + (xy[q + 1] - my) * 1.6f;
            quad(L_BG, halo, glow);
            rounded_quad(L_FG, xy, rr, body);
        } else {
            /* the empty path: a dot under each stripe's place */
            float a = s0 + (w + slant) * 0.5f, d = 2.5f * ui;
            float x = cx + cosf(a) * rm, y = cy + sinf(a) * rm;
            float xy[8] = {x - d, y - d, x + d, y - d, x + d, y + d, x - d, y + d};
            quad(L_FG, xy, dots);
        }
    }
}

static void build_speedometer(float px, float py, float size, float ui, const Car *you) {
    if (!you) return;
    Engine e;
    int has = read_engine(you->mph, &e);
    float cx = px + size * 0.5f, cy = py + size * 0.5f, R = size * 0.44f, band = 24 * ui;
    const float A0 = 2.3562f, SWEEP = 4.7124f; /* from bottom left, clockwise, 270 degrees */
    char buf[32];

    /* Before the start the car is held: speed 0, neutral, and the needle
       follows the throttle as the engine revs. The start: any car's timer
       (cLaps+0xBC) running. It is no single race clock: each car's restarts
       now and then (a respawn), so one car's alone can read 0 mid-race. */
    Progress progress[16];
    int n = read_progress(progress, 16), held = n > 0;
    for (int i = 0; i < n; i++)
        if (progress[i].laps >= 0 && isfinite(progress[i].time) && progress[i].time > 0.05f &&
            progress[i].time < 100000.0f)
            held = 0;
    float max_rpm = has ? e.max_rpm : 6000;
    static float revs = 1000;
    float rpm;
    if (held || you->wrecked) {
        float target = held ? 1000 + clampf(you->accel, 0, 1) * (max_rpm * 0.97f - 1000) : 1000;
        revs += (target - revs) * (target > revs ? 0.12f : 0.06f);
        rpm = revs;
    } else {
        rpm = has ? e.rpm : 0;
        revs = rpm > 1000 ? rpm : 1000;
    }
    float top = max_rpm; /* the rev limiter: the red zone fills when the engine hits it */
    float red = max_rpm * 0.9f;
    float lit = clampf(rpm / top, 0, 1);

    /* Two zones of stripes, blue to the red line and red to the limiter */
    float a_red = A0 + SWEEP * clampf(red / top, 0, 1), a_lit = A0 + SWEEP * lit, gap = 0.035f;
    gauge_zone(cx, cy, R - band, R, A0, a_red - gap * 0.5f, a_lit, COL(47, 211, 245, 255), COL(47, 211, 245, 30),
               COL(47, 211, 245, 90), ui);
    gauge_zone(cx, cy, R - band, R, a_red + gap * 0.5f, A0 + SWEEP, a_lit,
               COL(244, 63, 70, 255), COL(244, 63, 70, 36), COL(244, 63, 70, 110), ui);

    /* The frame: a thin offset arc outside, a shorter one inside */
    arc(L_FG, cx, cy, R + 7 * ui, R + 9 * ui, A0, A0 + SWEEP, COL(47, 211, 245, 120));
    arc(L_FG, cx, cy, R - band - 9 * ui, R - band - 7 * ui, A0 + SWEEP * 0.08f, A0 + SWEEP * 0.62f,
        COL(47, 211, 245, 70));

    /* Notches every 1000 rpm, no numbers */
    for (int k = 0; k * 1000 <= (int)top; k++) {
        float a = A0 + SWEEP * k * 1000.0f / top, c = cosf(a), sn = sinf(a);
        float r0 = R + 12 * ui, r1 = R + (k % 5 == 0 ? 24 : 19) * ui;
        line(L_FG, cx + c * r0, cy + sn * r0, cx + c * r1, cy + sn * r1, 3 * ui,
             k * 1000 > red ? COL(244, 63, 70, 200) : COL(47, 211, 245, 170));
    }

    /* Shift stripes past the end of the arc, like the power bar's red ones */
    float along = dot3(you->vel, you->rot[2]);
    int shift = !held && !you->wrecked && has && rpm >= e.shift_rpm * 0.97f;
    int blink = (GetTickCount64() / 120) & 1;
    for (int k = 0; k < 3; k++) {
        float a = A0 + SWEEP + 0.10f + 0.085f * k, c = cosf(a), sn = sinf(a);
        float tx = -sn, ty = c; /* along the arc */
        float r0 = R - band + 2 * ui, r1 = R - 2 * ui, slant = 7 * ui;
        float xy[8] = {cx + c * r0, cy + sn * r0, cx + c * r1 + tx * slant, cy + sn * r1 + ty * slant,
                       cx + c * r1 + tx * (slant + 9 * ui), cy + sn * r1 + ty * (slant + 9 * ui),
                       cx + c * r0 + tx * 9 * ui, cy + sn * r0 + ty * 9 * ui};
        int on = shift && blink;
        if (on) {
            float mx = (xy[0] + xy[2] + xy[4] + xy[6]) / 4, my = (xy[1] + xy[3] + xy[5] + xy[7]) / 4, halo[8];
            for (int q = 0; q < 8; q += 2) {
                halo[q] = mx + (xy[q] - mx) * 1.8f;
                halo[q + 1] = my + (xy[q + 1] - my) * 1.8f;
            }
            quad(L_BG, halo, COL(244, 63, 70, 60));
        }
        quad(L_FG, xy, on ? C_RED_ON : C_RED_OFF);
    }

    /* Gear: N standing, held or wrecked (the car tumbles, then respawns: its
       speed means nothing), R rolling backwards */
    int stopped = held || you->wrecked;
    float speed = stopped ? 0 : len3(you->vel);
    if (stopped || speed < 0.5f) snprintf(buf, sizeof buf, "N");
    else if (along < -0.5f) snprintf(buf, sizeof buf, "R");
    else if (has) snprintf(buf, sizeof buf, "%d", e.shown);
    else snprintf(buf, sizeof buf, "-");
    float gs = 120 * ui;
    glow_text(cx - text_width(gs, buf) * 0.5f, cy - gs * 0.78f, gs, shift && blink ? C_RED : C_WHITE,
              shift ? C_GLOW_RED : C_GLOW, buf);

    snprintf(buf, sizeof buf, "%.0f", speed * (g_mph ? 2.23694f : 3.6f));
    float ss = 56 * ui;
    glow_text(cx - text_width(ss, buf) * 0.5f, cy + 14 * ui, ss, C_WHITE, C_GLOW, buf);
    const char *unit = g_mph ? "MPH" : "KM/H";
    text(cx - text_width(18 * ui, unit) * 0.5f, cy + 14 * ui + ss, 18 * ui, C_LABEL, unit);

    if (g_debug) {
        float x = px - 250 * ui, y = py + size - 130 * ui, w = 230 * ui;
        rect(L_BG, x - 10 * ui, y - 10 * ui, w + 20 * ui, 140 * ui, C_PANEL);
        snprintf(buf, sizeof buf, "STEERING %+.2f", you->steer);
        bar(x, y, w, ui, buf, you->steer, C_WHITE, 1);
        float angle = drift_angle(you);
        snprintf(buf, sizeof buf, "SLIP %.1f DEG", angle);
        bar(x, y + 40 * ui, w, ui, buf, angle / 60.0f, you->drifting ? C_DRIFT : C_WHITE, 1);
        if (has) {
            snprintf(buf, sizeof buf, "%.0f RPM  %d/%d (+%d)%s", e.rpm, e.gear, e.gears, e.shown - e.gear,
                     held ? " HELD" : "");
            text(x, y + 84 * ui, 20 * ui, C_LABEL, buf);
        }
    }
}

/* Whether a race is running: the race's frame counter moved in the last
   0.4 s (it stops in menus, the pause screen and loading), and you have not
   finished. */
/* (0xD8B104, once used for pause-menu HUD hiding, is no longer
   consulted: it is also 1 in rotated/clean camera views.) */
static int race_running(const Car *you) {
    static DWORD last;
    static ULONGLONG moved;
    static int was = -1;
    int running = 0;
    if (you && word(RUN_STATE) == RUN_STATE_VTABLE) {
        DWORD race = word(RUN_STATE + 0x10), frame = race ? word(race + 0x1A738) : 0;
        ULONGLONG now = GetTickCount64();
        if (frame != last) moved = now, last = frame;
        running = frame && now - moved < 400;
        if (running) {
            Progress progress[16];
            int n = read_progress(progress, 16);
            const Progress *mine = you->slot < n ? &progress[you->slot] : NULL;
            /* Countdown staging: the race timer has not begun
               (time 0), so keep the HUD hidden until GO. The
               0xD8B104 byte is deliberately not used here: besides
               the pause menu it is also 1 in the rotated/clean
               camera views, where hiding the HUD left the rotated
               map unexercisable (2026-12-12). The HUD therefore
               now shows over the pause menu too; F8 hides it. */
            if (!mine || mine->time <= 0) running = 0;
            else if (mine->total_laps > 0 && mine->laps >= mine->total_laps)
                running = 0; /* finished: the results screen */
        }
    }
    if (running != was) say("race %s", running ? "running: HUD on" : "not running: HUD hidden");
    if (running && !was) want_game_font();
    was = running;
    return running;
}

static void build(float W, float H) {
    for (int i = 0; i < L_COUNT; i++) g_layers[i].n = 0;
    float ui = H / 1080.0f * 0.75f; /* a bit smaller than 1:1 at 1080p */
    Car cars[16];
    int count = read_cars(cars, 16);
    float cam[4][4];
    int has_camera = read_camera(cam);
    /* Which car is ours? Bit 4 clear + bit 3 clear is not enough:
       the host masters a stand-in station's slots itself, so they
       also read local-human (0x42) — last-match-wins anchored the
       whole HUD (map, speedometer) on a parked stand-in while the
       real car drew as a pink "other player" (2026-12-12). The
       game camera rides on the local car, so take the candidate
       nearest its eye — but lock that slot only once the pick is
       confident (camera within ~12 m of it): grid/cinematic
       cameras at GO can sit nearer a stand-in, and locking then
       anchored the whole race on the wrong car (2026-12-12). A
       candidate with live inputs (throttle/brake/steer) also
       identifies ours, since remote cars carry none here. A
       locked slot is dropped again if the camera leaves it far
       behind while another candidate comes within reach. */
    static int you_slot = -1;
    const Car *you = NULL, *sticky = NULL, *nearest = NULL, *active = NULL;
    float sticky_d2 = 1e30f, near_d2 = 1e30f, act_d2 = 1e30f;
    for (int i = 0; i < count; i++) {
        Car *c = &cars[i];
        if (!c->local || c->ai) continue;
        if (!you) you = c;
        float d2 = 1e30f;
        if (has_camera) {
            float dx = c->pos[0] - cam[0][0], dy = c->pos[1] - cam[0][1],
                  dz = c->pos[2] - cam[0][2];
            d2 = dx * dx + dy * dy + dz * dz;
            if (d2 < near_d2) near_d2 = d2, nearest = c;
        }
        if (c->accel > 0.02f || c->brake > 0.02f || fabsf(c->steer) > 0.02f) {
            if (d2 < act_d2) act_d2 = d2, active = c;
        }
        if (c->slot == you_slot) sticky = c, sticky_d2 = d2;
    }
    /* Until the pick is confident, no car is shown as the player
       at all: the HUD stays hidden rather than anchoring on a
       stand-in (2026-12-12). Confidence: an earlier lock, an
       input-active car near the camera, or the nearest car well
       within camera reach. */
    int confident = 0;
    if (sticky && (!has_camera || sticky_d2 <= 625.0f || !nearest || near_d2 >= 144.0f)) {
        you = sticky;
        confident = 1;
    } else if (active && act_d2 < 625.0f) {
        you = active;
        confident = 1;
    } else if (nearest) {
        you = nearest;
        confident = near_d2 < 144.0f;
    }
    if (!race_running(you)) {
        you_slot = -1; /* next race re-picks at the grid */
        /* Outside a race (menus): nothing drawn here. The login
           screen's key prompts are the game's own prompt bar, driven
           from overlay() (promptbar_drive). */
        return;
    }
    if (!confident || !you) return; /* not sure it is us: show nothing */
    if (you->slot != you_slot) {
        you_slot = you->slot;
        say("local car: slot %d (%s)", you->slot, you->name);
    }
    for (int i = 0; i < count; i++)
        for (int k = 0; k < 3; k++) cars[i].pos[k] += cars[i].vel[k] * g_lead;
    remember(you);

    float margin = 24 * ui, mw = 440 * ui, mh = 300 * ui, gauge = 400 * ui;
    float cam_fwd[3] = {0, 0, 0}, cam_right[3] = {0, 0, 0};
    if (has_camera) {
        for (int k = 0; k < 3; k++) {
            cam_fwd[k] = cam[3][k];
            cam_right[k] = -cam[1][k];
        }
    }
    g_world_layer = L_MAP;
    build_map(margin, H - mh - margin, mw, mh, ui, cars, count, you, has_camera ? cam_fwd : NULL,
              has_camera ? cam_right : NULL);
    build_standings(margin, margin, ui, cars, count, you);
    build_speedometer(W - gauge - margin, H - gauge - margin, gauge, ui, you);
    if (g_debug && has_camera) {
        View v;
        camera_view(&v, cam, 0, 0, W, H);
        g_world_layer = L_WORLD;
        g_label_bounds.left = g_label_bounds.top = 0;
        g_label_bounds.right = (LONG)W;
        g_label_bounds.bottom = (LONG)H;
        draw_world(&v, ui, cars, count, you);
        g_world_layer = L_MAP;
    }
}

/* ---- Rendering ----------------------------------------------------------- */

/* The map is drawn opaque into g_map_rt, then onto the screen faded at its
   sides: fading the finished picture, not each piece of road, so where road
   pieces overlap nothing shows through. A render target lives in the default
   pool and must be gone before the device resets: hook_reset releases it, and
   so does the first frame after g_release_rt is set (unloading). */
static HRESULT WINAPI hook_reset(IDirect3DDevice9 *d, D3DPRESENT_PARAMETERS *pp);
static void hook_reset_slot(void **vtable);
static IDirect3DTexture9 *g_map_rt;
static int g_map_rt_w, g_map_rt_h, g_map_offscreen;
static volatile LONG g_release_rt;
static void release_map_rt(void) {
    if (g_map_rt) IDirect3DTexture9_Release(g_map_rt);
    g_map_rt = NULL;
}

static void flush(IDirect3DDevice9 *d, int layer, int textured) {
    Layer *l = &g_layers[layer];
    if (!l->n || (textured && !g_texture)) return;
    if (textured) {
        IDirect3DDevice9_SetTexture(d, 0, (IDirect3DBaseTexture9 *)g_texture);
        IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_COLOROP, D3DTOP_MODULATE);
        IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_ALPHAOP, D3DTOP_MODULATE);
    } else {
        IDirect3DDevice9_SetTexture(d, 0, NULL);
        IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_COLOROP, D3DTOP_SELECTARG2);
        IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_ALPHAOP, D3DTOP_SELECTARG2);
    }
    IDirect3DDevice9_SetRenderState(d, D3DRS_SCISSORTESTENABLE, layer == L_MAP && !g_map_offscreen);
    if (layer == L_MAP) IDirect3DDevice9_SetScissorRect(d, &g_map_rect);
    for (int i = 0; i < l->n; i += 30000) {
        int n = l->n - i < 30000 ? l->n - i : 30000;
        IDirect3DDevice9_DrawPrimitiveUP(d, D3DPT_TRIANGLELIST, n / 3, l->v + i, sizeof(Vtx));
    }
}

#define FADE_X 0.28f /* of the map's width, faded on each side */
#define FADE_Y 0.32f
static float fade_at(float t, float band) { /* t: 0..1 across */
    float e = clampf(fminf(t, 1 - t) / band, 0, 1);
    return e * e * (3 - 2 * e);
}

/* 0: could not, draw the map straight onto the screen instead. */
static int draw_map_offscreen(IDirect3DDevice9 *d, IDirect3DSurface9 *backbuffer) {
    Layer *l = &g_layers[L_MAP];
    int w = g_map_rect.right - g_map_rect.left, h = g_map_rect.bottom - g_map_rect.top;
    if (!l->n || w <= 0 || h <= 0) return 1;
    if ((*(void ***)d)[16] != (void *)hook_reset) return 0; /* a Reset would fail with it alive */
    if (g_map_rt && (g_map_rt_w != w || g_map_rt_h != h)) release_map_rt();
    if (!g_map_rt) {
        static int complained;
        if (FAILED(IDirect3DDevice9_CreateTexture(d, w, h, 1, D3DUSAGE_RENDERTARGET, D3DFMT_A8R8G8B8,
                                                  D3DPOOL_DEFAULT, &g_map_rt, NULL))) {
            g_map_rt = NULL;
            if (!complained++) say("map render target failed: the map is drawn without its fade");
            return 0;
        }
        g_map_rt_w = w, g_map_rt_h = h;
    }
    IDirect3DSurface9 *surface = NULL;
    if (FAILED(IDirect3DTexture9_GetSurfaceLevel(g_map_rt, 0, &surface))) return 0;
    IDirect3DDevice9_SetRenderTarget(d, 0, surface);
    IDirect3DDevice9_SetRenderState(d, D3DRS_SCISSORTESTENABLE, FALSE);
    IDirect3DDevice9_Clear(d, 0, NULL, D3DCLEAR_TARGET, 0, 1.0f, 0);
    for (int i = 0; i < l->n; i++) l->v[i].x -= (float)g_map_rect.left, l->v[i].y -= (float)g_map_rect.top;
    /* alpha accumulates as coverage; colour ends up premultiplied */
    IDirect3DDevice9_SetRenderState(d, D3DRS_SEPARATEALPHABLENDENABLE, TRUE);
    IDirect3DDevice9_SetRenderState(d, D3DRS_SRCBLENDALPHA, D3DBLEND_ONE);
    IDirect3DDevice9_SetRenderState(d, D3DRS_DESTBLENDALPHA, D3DBLEND_INVSRCALPHA);
    g_map_offscreen = 1;
    flush(d, L_MAP, 0);
    g_map_offscreen = 0;
    IDirect3DDevice9_SetRenderState(d, D3DRS_SEPARATEALPHABLENDENABLE, FALSE);
    IDirect3DDevice9_SetRenderTarget(d, 0, backbuffer);
    IDirect3DSurface9_Release(surface);

    /* Onto the screen as a grid, each corner scaled by the fade */
    enum { GX = 24, GY = 16 };
    l->n = 0;
    for (int y = 0; y < GY; y++)
        for (int x = 0; x < GX; x++) {
            float u[2] = {(float)x / GX, (float)(x + 1) / GX}, v[2] = {(float)y / GY, (float)(y + 1) / GY};
            DWORD c[2][2];
            for (int a = 0; a < 2; a++)
                for (int b = 0; b < 2; b++) {
                    DWORD f = (DWORD)(255 * fade_at(u[a], FADE_X) * fade_at(v[b], FADE_Y));
                    c[a][b] = (f << 24) | (f << 16) | (f << 8) | f;
                }
            float x0 = g_map_rect.left + u[0] * w, x1 = g_map_rect.left + u[1] * w;
            float y0 = g_map_rect.top + v[0] * h, y1 = g_map_rect.top + v[1] * h;
            put(L_MAP, x0, y0, c[0][0], u[0], v[0]);
            put(L_MAP, x1, y0, c[1][0], u[1], v[0]);
            put(L_MAP, x1, y1, c[1][1], u[1], v[1]);
            put(L_MAP, x0, y0, c[0][0], u[0], v[0]);
            put(L_MAP, x1, y1, c[1][1], u[1], v[1]);
            put(L_MAP, x0, y1, c[0][1], u[0], v[1]);
        }
    IDirect3DDevice9_SetTexture(d, 0, (IDirect3DBaseTexture9 *)g_map_rt);
    IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_COLOROP, D3DTOP_MODULATE);
    IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_ALPHAOP, D3DTOP_MODULATE);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_MINFILTER, D3DTEXF_POINT);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_MAGFILTER, D3DTEXF_POINT);
    IDirect3DDevice9_SetRenderState(d, D3DRS_SRCBLEND, D3DBLEND_ONE); /* premultiplied */
    IDirect3DDevice9_DrawPrimitiveUP(d, D3DPT_TRIANGLELIST, l->n / 3, l->v, sizeof(Vtx));
    IDirect3DDevice9_SetRenderState(d, D3DRS_SRCBLEND, D3DBLEND_SRCALPHA);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_MINFILTER, D3DTEXF_LINEAR);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_MAGFILTER, D3DTEXF_LINEAR);
    IDirect3DDevice9_SetTexture(d, 0, NULL);
    return 1;
}

static void setup_states(IDirect3DDevice9 *d) {
    static const DWORD states[][2] = {
        {D3DRS_ZENABLE, FALSE}, {D3DRS_ZWRITEENABLE, FALSE}, {D3DRS_ALPHATESTENABLE, FALSE},
        {D3DRS_ALPHABLENDENABLE, TRUE}, {D3DRS_SRCBLEND, D3DBLEND_SRCALPHA},
        {D3DRS_DESTBLEND, D3DBLEND_INVSRCALPHA}, {D3DRS_BLENDOP, D3DBLENDOP_ADD},
        {D3DRS_SEPARATEALPHABLENDENABLE, FALSE}, {D3DRS_CULLMODE, D3DCULL_NONE},
        {D3DRS_LIGHTING, FALSE}, {D3DRS_FOGENABLE, FALSE}, {D3DRS_STENCILENABLE, FALSE},
        {D3DRS_FILLMODE, D3DFILL_SOLID}, {D3DRS_COLORWRITEENABLE, 0xF},
        {D3DRS_SRGBWRITEENABLE, FALSE}, {D3DRS_CLIPPING, TRUE}, {D3DRS_SHADEMODE, D3DSHADE_GOURAUD},
        {D3DRS_MULTISAMPLEANTIALIAS, FALSE}, {D3DRS_ANTIALIASEDLINEENABLE, FALSE},
    };
    for (size_t i = 0; i < sizeof states / sizeof states[0]; i++)
        IDirect3DDevice9_SetRenderState(d, (D3DRENDERSTATETYPE)states[i][0], states[i][1]);
    IDirect3DDevice9_SetVertexShader(d, NULL);
    IDirect3DDevice9_SetPixelShader(d, NULL);
    IDirect3DDevice9_SetFVF(d, VTX_FVF);
    IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_COLORARG1, D3DTA_TEXTURE);
    IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_COLORARG2, D3DTA_DIFFUSE);
    IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_ALPHAARG1, D3DTA_TEXTURE);
    IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_ALPHAARG2, D3DTA_DIFFUSE);
    IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_TEXCOORDINDEX, 0);
    IDirect3DDevice9_SetTextureStageState(d, 0, D3DTSS_TEXTURETRANSFORMFLAGS, D3DTTFF_DISABLE);
    IDirect3DDevice9_SetTextureStageState(d, 1, D3DTSS_COLOROP, D3DTOP_DISABLE);
    IDirect3DDevice9_SetTextureStageState(d, 1, D3DTSS_ALPHAOP, D3DTOP_DISABLE);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_MINFILTER, D3DTEXF_LINEAR);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_MAGFILTER, D3DTEXF_LINEAR);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_MIPFILTER, D3DTEXF_NONE);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_ADDRESSU, D3DTADDRESS_CLAMP);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_ADDRESSV, D3DTADDRESS_CLAMP);
    IDirect3DDevice9_SetSamplerState(d, 0, D3DSAMP_SRGBTEXTURE, FALSE);
}

static int key_pressed(int vk) {
    static SHORT previous[256];
    SHORT now = GetAsyncKeyState(vk) & 0x8000;
    int pressed = now && !previous[vk];
    previous[vk] = now;
    return pressed;
}

static int game_has_focus(void) {
    DWORD pid = 0;
    GetWindowThreadProcessId(GetForegroundWindow(), &pid);
    return pid == GetCurrentProcessId();
}

#define FE_MANAGER 0x00D64E0Cu /* frontend movie manager singleton */

/* The credentials screen is up: the manager's +0x0C is its movie
   stack (promptbar always at index 1), +0x54 the top index
   (signed -1 before the first push). The credentials movie
   (onlineprofilecreation, or createsave/signin in other flows)
   is on top then; at the main menu the promptbar is on top, in
   a race the Letterbox movie. (mgr+0x14 alone is a stale stack
   slot, not the top.) Sampled live in both states, 2026-12-12. */
static int login_screen_up(void) {
    static const char *const names[] = {"onlineprofile", "createsave", "profilecreation", "signin"};
    DWORD mgr = word(FE_MANAGER);
    DWORD top;
    char name[24];
    int depth, named = 0;
    if (!mgr) return 0;
    depth = (int)word(mgr + 0x54);
    if (depth < 0 || depth > 8) return 0;
    top = word(mgr + 0x0C + 4 * depth);
    if (!top) return 0;
    if (!peek(top + 0x14, name, sizeof name - 1)) return 0;
    name[sizeof name - 1] = 0;
    for (int i = 0; i < (int)(sizeof names / sizeof names[0]) && !named; i++)
        named = !strncmp(name, names[i], strlen(names[i]));
    return named;
}

/* Whether the race frame counter is moving (menus: stopped), without
   race_running's finished-laps check: gates clipboard pasting to
   menus, where the keys cannot steer a car. */
static int race_active_now(void) {
    static DWORD last;
    static ULONGLONG moved;
    if (word(RUN_STATE) != RUN_STATE_VTABLE) return 0;
    DWORD race = word(RUN_STATE + 0x10), frame = race ? word(race + 0x1A738) : 0;
    ULONGLONG now = GetTickCount64();
    if (frame != last) moved = now, last = frame;
    int running = frame && now - moved < 400;
    return running;
}

static void type_scan(WORD scan, int up) {
    INPUT in = {0};
    in.type = INPUT_KEYBOARD;
    in.ki.wScan = scan;
    in.ki.dwFlags = KEYEVENTF_SCANCODE | (up ? KEYEVENTF_KEYUP : 0);
    SendInput(1, &in, sizeof in);
}

/* Paste the clipboard into the focused text field as synthesized
   keys: the login movie takes no WM_PASTE, and typing a password
   there is slow. Printable ASCII only, at most 32 chars (the fields
   take 16); keys go through VkKeyScanEx for the active layout, so
   each character lands as typed whatever the layout. The keys are
   sent one per few frames by paste_drive(), never with a Sleep in
   this hook: the game polls its keyboard device on this thread
   between frames, so a key held only while the hook sleeps is down
   and up again before the next poll and never registers. */
typedef struct {
    WORD scan;
    int shift;
    int altgr; /* Ctrl+Alt held with the key (e.g. $ on the hu layout) */
} PasteKey;
/* The whole paste goes out as a burst of key events inside a
   single Present (verified 2026-12-12: the game's keyboard path
   buffers events, so the string lands instantly and exactly —
   repeats included — where per-frame state pacing merged them). */
#define PASTE_SETTLE_FRAMES 1

static PasteKey g_paste_keys[32];
static int g_paste_count, g_paste_index, g_paste_phase; /* 0: modifiers down, 1: key down, 2: key up, 3: gap */
static int g_paste_shift_down, g_paste_char_down, g_paste_altgr_down, g_paste_delay;
static long g_paste_frame, g_paste_until_frame, g_paste_delay_since_frame;
static WORD g_paste_shift_scan, g_paste_ctrl_scan, g_paste_alt_scan;

static void paste_clipboard(void) {
    char text[64];
    int n = 0;
    if (!OpenClipboard(NULL)) return;
    HANDLE h = GetClipboardData(CF_TEXT);
    if (h) {
        const char *p = GlobalLock(h);
        if (p) {
            while (p[n] && n < (int)sizeof text - 1) { text[n] = p[n]; n++; }
            GlobalUnlock(h);
        }
    }
    if (!n) {
        h = GetClipboardData(CF_UNICODETEXT);
        if (h) {
            const wchar_t *p = GlobalLock(h);
            if (p) n = WideCharToMultiByte(CP_ACP, 0, p, -1, text, sizeof text - 1, NULL, NULL);
            if (p) GlobalUnlock(h);
            if (n < 0) n = 0;
        }
    }
    CloseClipboard();
    HKL layout = GetKeyboardLayout(0);
    g_paste_shift_scan = (WORD)MapVirtualKeyExA(VK_SHIFT, MAPVK_VK_TO_VSC_EX, layout);
    g_paste_ctrl_scan = (WORD)MapVirtualKeyExA(VK_CONTROL, MAPVK_VK_TO_VSC_EX, layout);
    g_paste_alt_scan = (WORD)MapVirtualKeyExA(VK_MENU, MAPVK_VK_TO_VSC_EX, layout);
    g_paste_count = 0;
    {
        char skipped[40];
        int sk = 0;
        for (int i = 0; i < n && g_paste_count < 32; i++) {
            unsigned char c = (unsigned char)text[i];
            SHORT scan;
            int mods;
            WORD vk, sc;
            int altgr = 0;
            if (c < 0x20 || c > 0x7E) continue;
            scan = VkKeyScanExA(c, layout);
            if (scan < 0) { if (sk < (int)sizeof skipped - 1) skipped[sk++] = (char)c; continue; }
            mods = HIBYTE(scan);
            /* AltGr characters report Ctrl+Alt (6, plus Shift = 7):
               type those with Ctrl+Alt held. A lone Ctrl or Alt
               modifier is a control combination, not a character. */
            if ((mods & 6) == 6) altgr = 1;
            else if (mods & 6) { if (sk < (int)sizeof skipped - 1) skipped[sk++] = (char)c; continue; }
            vk = LOBYTE(scan);
            sc = (WORD)MapVirtualKeyExA(vk, MAPVK_VK_TO_VSC_EX, layout);
            if (!sc) { if (sk < (int)sizeof skipped - 1) skipped[sk++] = (char)c; continue; }
            g_paste_keys[g_paste_count].scan = sc;
            g_paste_keys[g_paste_count].shift = mods & 1;
            g_paste_keys[g_paste_count].altgr = altgr;
            g_paste_count++;
        }
        skipped[sk] = 0;
        if (g_paste_count) {
            g_paste_index = 0;
            g_paste_phase = 0;
            /* Settle before the first keystroke: the game's input
               device reacquires after a focus change and drops keys
               sent in that window (first chars of a paste lost). */
            g_paste_delay = 1;
            g_paste_delay_since_frame = g_paste_frame;
            g_paste_until_frame = g_paste_frame + PASTE_SETTLE_FRAMES;
            say("pasted %d chars from the clipboard (layout %08lx%s%s)", g_paste_count,
                (unsigned long)(UINT_PTR)layout, sk ? ", skipped: " : "", skipped);
        } else if (sk) {
            say("paste: nothing typeable (layout %08lx, skipped: %s)",
                (unsigned long)(UINT_PTR)layout, skipped);
        }
    }
}

/* Advance the paste; called every frame. Waits for focus and for
   the Ctrl+V chord release (below), then sends the whole queued
   string as one burst of key events in a single frame. */
static void paste_drive(void) {
    PasteKey *k;
    g_paste_frame++;
    if (!g_paste_count) return;
    if (!game_has_focus()) {
        k = &g_paste_keys[g_paste_index];
        if (g_paste_char_down) type_scan(k->scan, 1);
        if (g_paste_shift_down) type_scan(g_paste_shift_scan, 1);
        if (g_paste_altgr_down) {
            type_scan(g_paste_ctrl_scan, 1);
            type_scan(g_paste_alt_scan, 1);
        }
        g_paste_count = 0;
        g_paste_phase = 0;
        g_paste_char_down = g_paste_shift_down = g_paste_altgr_down = g_paste_delay = 0;
        say("paste aborted (focus lost)");
        return;
    }
    if (g_paste_delay) {
        /* The first keystroke must wait until the user's own
           Ctrl+V chord is fully released: sent while Ctrl is
           still held, it lands as a Ctrl+key control chord and
           the field swallows it (only the first char was lost at
           36 ms timings; the rest typed fine). Physical typing
           has no chord held, which is why it lands at any speed.
           Wait for release (+ one settle frame), capped at
           60 frames. */
        int chord_held = (GetAsyncKeyState(VK_CONTROL) & 0x8000) ||
                         (GetAsyncKeyState(VK_MENU) & 0x8000) ||
                         (GetAsyncKeyState('V') & 0x8000);
        if (chord_held && g_paste_frame - g_paste_delay_since_frame < 60) {
            g_paste_until_frame = g_paste_frame + PASTE_SETTLE_FRAMES;
            return;
        }
        if (g_paste_frame < g_paste_until_frame) return;
        g_paste_delay = 0;
    }
    /* Burst: every queued key event now, in this one frame. */
    while (g_paste_index < g_paste_count) {
        k = &g_paste_keys[g_paste_index++];
        if (k->altgr) {
            type_scan(g_paste_ctrl_scan, 0);
            type_scan(g_paste_alt_scan, 0);
        }
        if (k->shift) type_scan(g_paste_shift_scan, 0);
        type_scan(k->scan, 0);
        type_scan(k->scan, 1);
        if (k->shift) type_scan(g_paste_shift_scan, 1);
        if (k->altgr) {
            type_scan(g_paste_ctrl_scan, 1);
            type_scan(g_paste_alt_scan, 1);
        }
    }
    g_paste_count = 0;
    g_paste_phase = 0;
    g_paste_index = 0;
}

/* Keystroke sampler (2026-12-12): timestamps the user's own typing
   on the login screen to tune paste timings from measured holds and
   gaps instead of guesses. Edges are sampled once per Present, so
   values carry a frame of quantization; percentiles smooth that.
   Summaries are logged after 2 s idle. Our own injected paste keys
   and Ctrl/Alt chords are not sampled. */
static double ks_now_ms(void) {
    static LARGE_INTEGER freq;
    LARGE_INTEGER t;
    if (!freq.QuadPart) QueryPerformanceFrequency(&freq);
    QueryPerformanceCounter(&t);
    return (double)t.QuadPart * 1000.0 / (double)freq.QuadPart;
}

#define KS_MAX 1024
static int g_ks_hold[KS_MAX], g_ks_gap[KS_MAX], g_ks_rep[KS_MAX], g_ks_shift[KS_MAX];
static int g_ks_nhold, g_ks_ngap, g_ks_nrep, g_ks_nshift;
static BYTE g_ks_prev[256];
static double g_ks_down_t[256], g_ks_up_t[256];
static double g_ks_last_up, g_ks_last_activity, g_ks_shift_down_t;
static int g_ks_dirty, g_ks_shift_pending;

static void ks_push(int *arr, int *n, int v) {
    if (*n < KS_MAX) arr[(*n)++] = v;
}

static int ks_cmp(const void *a, const void *b) {
    return *(const int *)a - *(const int *)b;
}

static void ks_append(char *buf, size_t cap, const char *what, int *arr, int n) {
    char tmp[80];
    size_t used;
    if (!n) return;
    qsort(arr, (size_t)n, sizeof(int), ks_cmp);
    snprintf(tmp, sizeof tmp, "%s min%d p10=%d med%d max%d (n%d)  ", what, arr[0],
             arr[n / 10], arr[n / 2], arr[n - 1], n);
    used = strlen(buf);
    if (used < cap - 1) strncat(buf, tmp, cap - used - 1);
}

static int ks_trackable(int vk) {
    return (vk >= '0' && vk <= '9') || (vk >= 'A' && vk <= 'Z') || vk == VK_SPACE ||
           (vk >= 0xBA && vk <= 0xE2);
}

static void ks_poll(void) {
    double now;
    int ctrlalt, shift_down;
    if (g_paste_count || !game_has_focus() || !login_screen_up()) return;
    now = ks_now_ms();
    ctrlalt = (GetAsyncKeyState(VK_CONTROL) & 0x8000) || (GetAsyncKeyState(VK_MENU) & 0x8000);
    shift_down = (GetAsyncKeyState(VK_SHIFT) & 0x8000) != 0;
    if (shift_down && !g_ks_shift_pending && !g_ks_prev[VK_SHIFT]) {
        g_ks_shift_down_t = now;
        g_ks_shift_pending = 1;
    }
    if (!shift_down) g_ks_shift_pending = 0;
    g_ks_prev[VK_SHIFT] = (BYTE)shift_down;
    for (int vk = 0x20; vk <= 0xFE; vk++) {
        int down;
        if (!ks_trackable(vk)) continue;
        down = (GetAsyncKeyState(vk) & 0x8000) != 0;
        if (down && !g_ks_prev[vk]) {
            if (!ctrlalt) {
                g_ks_down_t[vk] = now;
                if (g_ks_up_t[vk] > 0 && now > g_ks_up_t[vk])
                    ks_push(g_ks_rep, &g_ks_nrep, (int)(now - g_ks_up_t[vk]));
                else if (g_ks_last_up > 0 && now > g_ks_last_up)
                    ks_push(g_ks_gap, &g_ks_ngap, (int)(now - g_ks_last_up));
                if (shift_down && g_ks_shift_pending) {
                    ks_push(g_ks_shift, &g_ks_nshift, (int)(now - g_ks_shift_down_t));
                    g_ks_shift_pending = 0;
                }
                g_ks_dirty = 1;
                g_ks_last_activity = now;
            }
        } else if (!down && g_ks_prev[vk]) {
            if (g_ks_down_t[vk] > 0) {
                ks_push(g_ks_hold, &g_ks_nhold, (int)(now - g_ks_down_t[vk]));
                g_ks_up_t[vk] = now;
                g_ks_last_up = now;
                g_ks_down_t[vk] = 0;
            }
        }
        g_ks_prev[vk] = (BYTE)down;
    }
    if (g_ks_dirty && g_ks_last_activity > 0 && now - g_ks_last_activity > 2000 &&
        g_ks_nhold + g_ks_ngap + g_ks_nrep >= 5) {
        char buf[512] = "";
        ks_append(buf, sizeof buf, "hold:", g_ks_hold, g_ks_nhold);
        ks_append(buf, sizeof buf, "gap:", g_ks_gap, g_ks_ngap);
        ks_append(buf, sizeof buf, "repeat:", g_ks_rep, g_ks_nrep);
        ks_append(buf, sizeof buf, "shiftlead:", g_ks_shift, g_ks_nshift);
        say("keysample: %s", buf);
        g_ks_nhold = g_ks_ngap = g_ks_nrep = g_ks_nshift = 0;
        g_ks_dirty = 0;
        g_ks_last_up = 0;
        memset(g_ks_down_t, 0, sizeof g_ks_down_t);
        memset(g_ks_up_t, 0, sizeof g_ks_up_t);
    }
}

/* ---- The game's prompt bar, reused for the login screen's keys ----
   The bottom-row prompts (ESC BACK, Enter SELECT, ...) are not drawn
   by this overlay: they belong to CommonUI::cLayer_PromptBar playing
   Prompt_Bar.gfx (docs/game-internals.md, "The prompt bar"). Slots
   A/B keep the screen's own prompts; X/Y/START gain Delete ("[space]
   cap" — legends are fixed per slot on PC: X=Space, Y=Tab, START=End,
   so Y's Tab is exact and X/START need their keyText_txt overwritten:
   done below too), Switch field and Paste. The screen's own slot
   texts and button mask are saved on entry and restored on exit. */
#define PROMPTBAR_VTABLE 0x00BBA98Cu

static DWORD promptbar_object(void) {
    DWORD mgr = word(FE_MANAGER);
    if (!mgr) return 0;
    DWORD table = word(mgr + 8);
    if (!table) return 0;
    DWORD pb = word(table); /* slot 0: the promptbar movie object */
    return pb && word(pb) == PROMPTBAR_VTABLE ? pb : 0;
}

/* Direct calls to the PB_* handler bodies (the dispatcher's cases):
   FUN_004da7a0 (BarOn) and FUN_004d9c90 (Buttons) on the promptbar
   object itself, via the __fastcall register trick (__thiscall
   bodies: ECX = this, dummy EDX, args on the stack; MSVC allows
   __thiscall only on member functions). The command-handler invoke
   by name did not reach these registrations in tests. */
typedef void (__fastcall *pb_baron_t)(void *);
typedef void (__fastcall *pb_direct_t)(void *, void *, DWORD);

static void pb_direct(DWORD fn_addr, DWORD pb, DWORD arg, const char *what) {
    pb_direct_t fn = NULL;
    memcpy(&fn, &fn_addr, sizeof fn);
    __try {
        fn((void *)(UINT_PTR)pb, NULL, arg);
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        say("promptbar direct %s failed", what);
    }
}

static void pb_baron_direct(DWORD pb) {
    pb_baron_t fn = NULL;
    DWORD fn_addr = 0x004DA7A0u;
    memcpy(&fn, &fn_addr, sizeof fn);
    __try {
        fn((void *)(UINT_PTR)pb);
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        say("promptbar direct BarOn failed");
    }
}

/* Set one slot's text directly: FUN_004da090(probe entry, text)
   writes "<entry>.text_txt.text" on the movie and re-measures its
   width. (PB_ButtonText/FUN_004dade0 only reached the skew bar in
   tests.) Entries (probe table 0xD14AB0, stride 0x1C):
   bar A/B/X/Y/START at 0xD14B90.., barskew at 0xD14C1C.. */
static void pb_set_slot(DWORD entry, const char *text) {
    typedef void (__fastcall *pb_slottext_t)(void *, void *, DWORD);
    pb_slottext_t fn = NULL;
    DWORD fn_addr = 0x004DA090u;
    memcpy(&fn, &fn_addr, sizeof fn);
    __try {
        fn((void *)(UINT_PTR)entry, NULL, (DWORD)(UINT_PTR)text);
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        say("promptbar set slot 0x%x failed", entry);
    }
}

/* A slot's key legend lives at "<slot>.icon_mc.keyText_txt.text"
   (fixed per slot by PB_ButtonText: X=KEY_SPACE, START=KEY_END).
   Set it through the movie's string setter directly: routing it
   through FUN_004da090 (by pointing a probe entry at the icon)
   stomps the entry's cached slot _x with the icon's local _x on
   every call, and the tick's lerp then keeps re-animating the
   slot position from there. */
static void pb_set_legend(DWORD entry, const char *icon_path, const char *text) {
    typedef void (__fastcall *pb_setter_t)(void *, void *, const char *, void *, int);
    DWORD pb = promptbar_object();
    DWORD wrap, movie, vt, fn_addr;
    pb_setter_t fn = NULL;
    char path[128];
    struct {
        int type;
        int pad;
        const char *str;
    } val;
    (void)entry;
    if (!pb) return;
    wrap = word(pb + 0x68);
    if (!wrap) return;
    movie = word(wrap + 4);
    vt = movie ? word(movie) : 0;
    fn_addr = vt ? word(vt + 0x2C) : 0;
    if (!fn_addr) return;
    memcpy(&fn, &fn_addr, sizeof fn);
    snprintf(path, sizeof path, "%s.keyText_txt.text", icon_path);
    val.type = 4;
    val.pad = 0;
    val.str = text;
    __try {
        fn((void *)(UINT_PTR)movie, NULL, path, &val, 1);
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        say("promptbar set legend %s failed", path);
    }
}

/* The X slot's PC icon is the narrow generic key; "Backspace" needs
   the wide-key frame the Enter slot uses (PC_GenKeyLong), via the
   movie's Invoke (vtable +0x48: path, &arg Value, &ret Value, 1). */
static void pb_icon_wide_x(void) {
    typedef void (__fastcall *pb_movie_invoke_t)(void *, void *, const char *, void *, void *, int);
    DWORD pb = promptbar_object();
    DWORD wrap, movie, vt, fn_addr;
    pb_movie_invoke_t fn = NULL;
    struct {
        int type;
        int pad;
        const char *str;
    } arg;
    struct {
        int type;
        int pad;
        void *ptr;
    } ret;
    if (!pb) return;
    wrap = word(pb + 0x68);
    if (!wrap) return;
    movie = word(wrap + 4);
    vt = movie ? word(movie) : 0;
    fn_addr = vt ? word(vt + 0x48) : 0;
    if (!fn_addr) return;
    memcpy(&fn, &fn_addr, sizeof fn);
    arg.type = 4;
    arg.pad = 0;
    arg.str = "PC_GenKeyLong";
    ret.type = 0x14;
    ret.pad = 0;
    ret.ptr = NULL;
    __try {
        fn((void *)(UINT_PTR)movie, NULL, "main.bar_mc.buttonX_mc.icon_mc.gotoAndStop", &ret, &arg, 1);
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        say("promptbar wide icon failed");
    }
}

/* Set a movieclip property through the movie setter (vtable +0x2C:
   path, &Value{type 3 = number, double}, 1). */
static void pb_set_prop(const char *path, double value) {
    typedef void (__fastcall *pb_setter_t)(void *, void *, const char *, void *, int);
    DWORD pb = promptbar_object();
    DWORD wrap, movie, vt, fn_addr;
    pb_setter_t fn = NULL;
    struct {
        int type;
        int pad;
        double num;
    } val;
    if (!pb) return;
    wrap = word(pb + 0x68);
    if (!wrap) return;
    movie = word(wrap + 4);
    vt = movie ? word(movie) : 0;
    fn_addr = vt ? word(vt + 0x2C) : 0;
    if (!fn_addr) return;
    memcpy(&fn, &fn_addr, sizeof fn);
    val.type = 3;
    val.pad = 0;
    val.num = value;
    __try {
        fn((void *)(UINT_PTR)movie, NULL, path, &val, 1);
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        say("promptbar set %s failed", path);
    }
}

/* Read a field's _x through FUN_004da090's probe (it stores
   "<entry0>._x" into entry[5] after setting "<entry0><entry1>"). */
static float pb_read_field_x(DWORD entry, const char *fieldpath, const char *text) {
    DWORD saved0 = *(DWORD *)(UINT_PTR)entry;
    DWORD saved1 = *(DWORD *)(UINT_PTR)(entry + 4);
    float x = 0, saved_x = 0;
    memcpy(&saved_x, (void *)(UINT_PTR)(entry + 20), sizeof saved_x);
    *(DWORD *)(UINT_PTR)entry = (DWORD)(UINT_PTR)fieldpath;
    *(DWORD *)(UINT_PTR)(entry + 4) = (DWORD)(UINT_PTR)".text";
    pb_set_slot(entry, text);
    memcpy(&x, (void *)(UINT_PTR)(entry + 20), sizeof x);
    memcpy((void *)(UINT_PTR)(entry + 20), &saved_x, sizeof saved_x); /* slot _x cache back */
    *(DWORD *)(UINT_PTR)entry = saved0;
    *(DWORD *)(UINT_PTR)(entry + 4) = saved1;
    return x;
}

static float g_pb_field_x_bar = -1e9f, g_pb_field_x_skew = -1e9f;

/* _xscale shrinks around the text field's top-left registration,
   drifting the legend left of the cap centre: offset _x by a
   stored base plus the recentring delta (idempotent per call). */
/* Recentring delta for the shrunk legend, and restore bias (0:
   restore to the captured base; eject restores scales/_x too, so
   reloads start from the movie's own state and cannot drift). */
#define PB_CENTER_DELTA (9)
#define PB_FIELD_RESTORE_BIAS (0)

static void pb_center_x_legend(DWORD entry, const char *fieldpath, float *base) {
    char path[128];
    if (*base == -1e9f) *base = pb_read_field_x(entry, fieldpath, "Backspace");
    snprintf(path, sizeof path, "%s._x", fieldpath);
    pb_set_prop(path, (double)*base + PB_CENTER_DELTA);
}

static float g_pb_text_x_bar = -1e9f, g_pb_text_x_skew = -1e9f;

/* The stretched Backspace cap reaches into its "Delete" label:
   shift the label right within its slot (the tick positions the
   slot itself, so this only widens the icon-to-text gap). */
static void pb_shift_x_text(DWORD entry, const char *textpath, float *base) {
    char path[128];
    if (*base == -1e9f) *base = pb_read_field_x(entry, textpath, "Delete");
    snprintf(path, sizeof path, "%s._x", textpath);
    pb_set_prop(path, (double)*base + 12);
}

#define PB_BAR_X 0x00D14BC8u
#define PB_BAR_Y 0x00D14BE4u
#define PB_BAR_START 0x00D14C00u
#define PB_SKEW_X 0x00D14C54u
#define PB_SKEW_Y 0x00D14C70u
#define PB_SKEW_START 0x00D14C8Cu

/* PB_ButtonText (FUN_004dade0) is re-sent by the login movie's AS at
   high frequency, resetting slot texts and legends each time, so
   writing from Present always loses the race to the next render.
   Detour it instead: on the login screen substitute our segments,
   then restore our legends (it resets them to KEY_* at its tail).
   Its prologue is `sub esp,0xa4` (6 bytes) — a clean detour point;
   the trampoline runs the stolen bytes and jumps back. */
typedef void (__fastcall *pb_buttontext_t)(void *, void *, const char *);
static DWORD g_pb_trampoline;
static BYTE g_pb_original[6];
static int g_pb_hook_installed;
static char g_pb_seg[320] = "TEXT_SELECT;TEXT_BACK;Delete;Switch field;Paste";

static volatile LONG g_pb_hook_busy;

static void __fastcall pb_buttontext_hook(void *self, void *dummy, const char *seg) {
    pb_buttontext_t orig = NULL;
    DWORD a = g_pb_trampoline;
    int up;
    memcpy(&orig, &a, sizeof orig);
    up = login_screen_up();
    /* While unfocused at the login screen, skip even the game's
       own PB_ButtonText (GFx text layout per call, re-sent at high
       frequency): at an uncapped present rate that alone pegged a
       core (2026-12-12). The screen is not visible then and the AS
       re-sends on refocus, so nothing is lost. */
    if (up && !game_has_focus()) return;
    /* Re-entrancy guard: the tail's GFx invokes can make the movie
       call ButtonText again (notably on screen transitions — after
       Enter/Continue at login the process once exploded into
       ~99 spinning threads with no sign-in traffic sent,
       2026-12-12). Nested calls run only the substitution. */
    if (InterlockedExchange(&g_pb_hook_busy, 1)) {
        orig(self, NULL, up ? g_pb_seg : seg);
        return;
    }
    orig(self, NULL, up ? g_pb_seg : seg);
    /* The login AS re-sends ButtonText at high frequency and the
       tail below is a dozen GFx invokes. Skipping it on some calls
       strobes the legends (the game's own tail resets them to
       KEY_* each call), so run it on every call while focused —
       the present rate is vsync-capped then. Skip only while
       unfocused, when the rate can be uncapped and per-call invokes
       pegged a core (2026-12-12); the next focused call reapplies. */
    if (up && game_has_focus()) {
        pb_set_legend(PB_BAR_X, "main.bar_mc.buttonX_mc.icon_mc", "Backspace");
        pb_set_legend(PB_SKEW_X, "main.barskew_mc.buttonX_mc.icon_mc", "Backspace");
        pb_set_legend(PB_BAR_START, "main.bar_mc.buttonSTART_mc.icon_mc", "Ctrl+V");
        pb_set_legend(PB_SKEW_START, "main.barskew_mc.buttonSTART_mc.icon_mc", "Ctrl+V");
        pb_icon_wide_x();
        /* "Backspace" is wider than the generic key cap: stretch
           the cap itself (a real Backspace key is wide) and keep
           the legend at full size. */
        pb_set_prop("main.bar_mc.buttonX_mc.icon_mc._xscale", 115);
        pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc._xscale", 115);
        pb_set_prop("main.bar_mc.buttonX_mc.icon_mc.keyText_txt._xscale", 68);
        pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc.keyText_txt._xscale", 68);
        pb_center_x_legend(PB_BAR_X, "main.bar_mc.buttonX_mc.icon_mc.keyText_txt", &g_pb_field_x_bar);
        pb_center_x_legend(PB_SKEW_X, "main.barskew_mc.buttonX_mc.icon_mc.keyText_txt",
                           &g_pb_field_x_skew);
        pb_shift_x_text(PB_BAR_X, "main.bar_mc.buttonX_mc.text_txt", &g_pb_text_x_bar);
        pb_shift_x_text(PB_SKEW_X, "main.barskew_mc.buttonX_mc.text_txt", &g_pb_text_x_skew);
    }
    InterlockedExchange(&g_pb_hook_busy, 0);
}

static void pb_hook_install(void) {
    BYTE *target = (BYTE *)(UINT_PTR)0x004DADE0u;
    BYTE *tramp;
    DWORD old;
    if (g_pb_hook_installed) return;
    g_pb_trampoline =
        (DWORD)(UINT_PTR)VirtualAlloc(NULL, 16, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
    if (!g_pb_trampoline) {
        say("promptbar: trampoline alloc failed");
        return;
    }
    tramp = (BYTE *)(UINT_PTR)g_pb_trampoline;
    memcpy(g_pb_original, target, 6);
    memcpy(tramp, target, 6);
    tramp[6] = 0xE9;
    *(LONG *)(tramp + 7) = (LONG)((target + 6) - (tramp + 11));
    if (!VirtualProtect(target, 6, PAGE_EXECUTE_READWRITE, &old)) {
        VirtualFree(tramp, 0, MEM_RELEASE);
        g_pb_trampoline = 0;
        return;
    }
    target[0] = 0xE9;
    *(LONG *)(target + 1) = (LONG)((BYTE *)pb_buttontext_hook - (target + 5));
    VirtualProtect(target, 6, old, &old);
    FlushInstructionCache(GetCurrentProcess(), target, 6);
    g_pb_hook_installed = 1;
    say("promptbar: PB_ButtonText hooked at %p", (void *)target);
}

static void pb_hook_remove(void) {
    BYTE *target = (BYTE *)(UINT_PTR)0x004DADE0u;
    DWORD old;
    if (!g_pb_hook_installed) return;
    /* Restore the icon scales and legend position we changed, so a
       reload (or plain eject) starts from the movie's own state. */
    {
        DWORD pb = promptbar_object();
        if (pb) *(DWORD *)(UINT_PTR)(pb + 0x324) &= ~0x1Cu; /* our mask bits */
    }
    pb_set_prop("main.bar_mc.buttonX_mc.icon_mc._xscale", 100);
    pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc._xscale", 100);
    pb_set_prop("main.bar_mc.buttonX_mc.icon_mc.keyText_txt._xscale", 100);
    pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc.keyText_txt._xscale", 100);
    if (g_pb_field_x_bar != -1e9f)
        pb_set_prop("main.bar_mc.buttonX_mc.icon_mc.keyText_txt._x",
                    (double)g_pb_field_x_bar + PB_FIELD_RESTORE_BIAS);
    if (g_pb_field_x_skew != -1e9f)
        pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc.keyText_txt._x",
                    (double)g_pb_field_x_skew + PB_FIELD_RESTORE_BIAS);
    if (g_pb_text_x_bar != -1e9f)
        pb_set_prop("main.bar_mc.buttonX_mc.text_txt._x",
                    (double)g_pb_text_x_bar + PB_FIELD_RESTORE_BIAS);
    if (g_pb_text_x_skew != -1e9f)
        pb_set_prop("main.barskew_mc.buttonX_mc.text_txt._x",
                    (double)g_pb_text_x_skew + PB_FIELD_RESTORE_BIAS);
    if (VirtualProtect(target, 6, PAGE_EXECUTE_READWRITE, &old)) {
        memcpy(target, g_pb_original, 6);
        VirtualProtect(target, 6, old, &old);
        FlushInstructionCache(GetCurrentProcess(), target, 6);
    }
    VirtualFree((void *)(UINT_PTR)g_pb_trampoline, 0, MEM_RELEASE);
    g_pb_trampoline = 0;
    g_pb_hook_installed = 0;
}

/* Slot i's C++ text at promptbar +0x78 + i*0x88 + 4, printable prefix. */
static void pb_slot_text(DWORD pb, int slot, char *buf, int max) {
    char raw[64];
    int n = max - 1 < (int)sizeof raw ? max - 1 : (int)sizeof raw;
    if (!peek(pb + 0x78 + slot * 0x88 + 4, raw, n)) {
        buf[0] = 0;
        return;
    }
    int i = 0;
    while (i < n && raw[i] >= 0x20 && raw[i] <= 0x7E) i++;
    memcpy(buf, raw, i);
    buf[i] = 0;
}

static int g_pb_applied, g_pb_logged;
static char g_pb_saved[5][64];
static char g_pb_saved_mask[16];
static ULONGLONG g_pb_last_apply, g_pb_since;

static void promptbar_drive(void) {
    int up = g_visible && login_screen_up();
    DWORD pb = up ? promptbar_object() : 0;
    if (up && pb) {
        ULONGLONG now = GetTickCount64();
        /* Texts and legends are maintained by the PB_ButtonText
           hook above (the login AS re-sends them constantly);
           here we only save/restore the screen's own prompts,
           show our slots (mask), and set the texts once so they
           are right before the next AS call. */
        if (!g_pb_since) g_pb_since = now;
        pb_hook_install();
        DWORD eff = word(pb + 0x324) | word(pb + 0x320);
        int due = !g_pb_applied && now - g_pb_since >= 600;
        if (g_pb_applied && (eff & 0x1C) != 0x1C) due = 1;
        if (!due || now - g_pb_last_apply < 200) return;
        g_pb_last_apply = now;
        if (!g_pb_applied) {
            char cur[5][64];
            for (int i = 0; i < 5; i++) pb_slot_text(pb, i, cur[i], sizeof cur[i]);
            for (int i = 0; i < 5; i++) strcpy(g_pb_saved[i], cur[i]);
            snprintf(g_pb_saved_mask, sizeof g_pb_saved_mask, "%u", word(pb + 0x324));
            /* Only rebuild the hook's segment string from the saved
               A/B texts if AS had actually set them by save time;
               on a fresh boot they can still be empty, which would
               blank the game's BACK/SELECT labels. */
            if (g_pb_saved[0][0] && g_pb_saved[1][0])
                snprintf(g_pb_seg, sizeof g_pb_seg, "%s;%s;Delete;Switch field;Paste",
                         g_pb_saved[0], g_pb_saved[1]);
            g_pb_applied = 1;
        }
        pb_baron_direct(pb);
        pb_set_slot(PB_BAR_X, "Delete");
        pb_set_slot(PB_SKEW_X, "Delete");
        pb_set_slot(PB_BAR_Y, "Switch field");
        pb_set_slot(PB_SKEW_Y, "Switch field");
        pb_set_slot(PB_BAR_START, "Paste");
        pb_set_slot(PB_SKEW_START, "Paste");
        pb_direct(0x004D9C90u, pb, eff | 0x1C, "Buttons");
        pb_set_legend(PB_BAR_X, "main.bar_mc.buttonX_mc.icon_mc", "Backspace");
        pb_set_legend(PB_SKEW_X, "main.barskew_mc.buttonX_mc.icon_mc", "Backspace");
        pb_set_legend(PB_BAR_START, "main.bar_mc.buttonSTART_mc.icon_mc", "Ctrl+V");
        pb_set_legend(PB_SKEW_START, "main.barskew_mc.buttonSTART_mc.icon_mc", "Ctrl+V");
        pb_icon_wide_x();
        pb_set_prop("main.bar_mc.buttonX_mc.icon_mc._xscale", 115);
        pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc._xscale", 115);
        pb_set_prop("main.bar_mc.buttonX_mc.icon_mc.keyText_txt._xscale", 68);
        pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc.keyText_txt._xscale", 68);
        pb_center_x_legend(PB_BAR_X, "main.bar_mc.buttonX_mc.icon_mc.keyText_txt", &g_pb_field_x_bar);
        pb_center_x_legend(PB_SKEW_X, "main.barskew_mc.buttonX_mc.icon_mc.keyText_txt",
                           &g_pb_field_x_skew);
        pb_shift_x_text(PB_BAR_X, "main.bar_mc.buttonX_mc.text_txt", &g_pb_text_x_bar);
        pb_shift_x_text(PB_SKEW_X, "main.barskew_mc.buttonX_mc.text_txt", &g_pb_text_x_skew);
        if (!g_pb_logged) {
            g_pb_logged = 1;
            say("promptbar: login prompts on (320=%u 324=%u 328=%u 32c=%u)", word(pb + 0x320),
                word(pb + 0x324), word(pb + 0x328), word(pb + 0x32C));
        }
        return;
    }
    g_pb_since = 0;
    if (g_pb_applied) {
        DWORD pb = promptbar_object();
        if (pb) {
            pb_set_slot(PB_BAR_X, g_pb_saved[2]);
            pb_set_slot(PB_SKEW_X, g_pb_saved[2]);
            pb_set_slot(PB_BAR_Y, g_pb_saved[3]);
            pb_set_slot(PB_SKEW_Y, g_pb_saved[3]);
            pb_set_slot(PB_BAR_START, g_pb_saved[4]);
            pb_set_slot(PB_SKEW_START, g_pb_saved[4]);
            /* PB_Buttons ignores a 0 mask, and the saved mask is
               often 0 (the login screen's own effective mask rides
               on +0x320): poke the field directly or our slots
               stay visible on the next screen. Clear only our
               three bits: a saved mask captured from a previous
               session's leftover 31 must not resurrect them. */
            *(DWORD *)(UINT_PTR)(pb + 0x324) =
                (DWORD)strtoul(g_pb_saved_mask, NULL, 10) & ~0x1Cu;
            pb_set_legend(PB_BAR_X, "main.bar_mc.buttonX_mc.icon_mc", "KEY_SPACE");
            pb_set_legend(PB_SKEW_X, "main.barskew_mc.buttonX_mc.icon_mc", "KEY_SPACE");
            pb_set_legend(PB_BAR_START, "main.bar_mc.buttonSTART_mc.icon_mc", "KEY_END");
            pb_set_legend(PB_SKEW_START, "main.barskew_mc.buttonSTART_mc.icon_mc", "KEY_END");
            pb_set_prop("main.bar_mc.buttonX_mc.icon_mc.keyText_txt._xscale", 100);
            pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc.keyText_txt._xscale", 100);
            pb_set_prop("main.bar_mc.buttonX_mc.icon_mc._xscale", 100);
            pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc._xscale", 100);
            if (g_pb_field_x_bar != -1e9f)
                pb_set_prop("main.bar_mc.buttonX_mc.icon_mc.keyText_txt._x",
                            (double)g_pb_field_x_bar + PB_FIELD_RESTORE_BIAS);
            if (g_pb_field_x_skew != -1e9f)
                pb_set_prop("main.barskew_mc.buttonX_mc.icon_mc.keyText_txt._x",
                            (double)g_pb_field_x_skew + PB_FIELD_RESTORE_BIAS);
            if (g_pb_text_x_bar != -1e9f)
                pb_set_prop("main.bar_mc.buttonX_mc.text_txt._x",
                            (double)g_pb_text_x_bar + PB_FIELD_RESTORE_BIAS);
            if (g_pb_text_x_skew != -1e9f)
                pb_set_prop("main.barskew_mc.buttonX_mc.text_txt._x",
                            (double)g_pb_text_x_skew + PB_FIELD_RESTORE_BIAS);
        }
        g_pb_applied = 0;
        g_pb_logged = 0;
        say("promptbar: restored");
    }
}

static volatile LONG g_failed;
static LONG g_frames;

/* Settings from overlay.ini next to the DLL, read every 30 frames:
     lead = seconds   moves every car along its velocity before drawing, to
                      line its box up with the frame on screen
     width_scale = k  each road edge is the node's width (+0x40) times k
                      from its centre (default 0.5: the width is the full
                      width) */
static void read_settings(void) {
    char path[MAX_PATH], value[32];
    snprintf(path, sizeof path, "%s\\overlay.ini", g_dir);
    GetPrivateProfileStringA("overlay", "lead", "0.033", value, sizeof value, path);
    float lead = (float)atof(value);
    if (lead != g_lead) say("lead %.4f s", lead);
    g_lead = lead;
    GetPrivateProfileStringA("overlay", "units", "kmh", value, sizeof value, path);
    g_mph = _stricmp(value, "mph") == 0;
    GetPrivateProfileStringA("overlay", "width_scale", "0.5", value, sizeof value, path);
    float scale = (float)atof(value);
    if (scale > 0 && scale != g_width_scale) say("width_scale %.3f", scale);
    if (scale > 0) g_width_scale = scale;
}

/* Saves the finished frame to capture.bmp when capture.request appears next
   to the DLL (checked every 30 frames), so the screen can be looked at from
   outside while the game is in exclusive fullscreen. */
static void capture(IDirect3DDevice9 *d, IDirect3DSurface9 *backbuffer, const D3DSURFACE_DESC *desc) {
    char request[MAX_PATH], path[MAX_PATH];
    snprintf(request, sizeof request, "%s\\capture.request", g_dir);
    if (g_frames % 30 || GetFileAttributesA(request) == INVALID_FILE_ATTRIBUTES) return;
    DeleteFileA(request);
    if (desc->Format != D3DFMT_X8R8G8B8 && desc->Format != D3DFMT_A8R8G8B8) {
        say("capture: back buffer format %d not supported", (int)desc->Format);
        return;
    }
    IDirect3DSurface9 *source = backbuffer, *resolved = NULL, *copy = NULL;
    if (desc->MultiSampleType != D3DMULTISAMPLE_NONE) {
        if (FAILED(IDirect3DDevice9_CreateRenderTarget(d, desc->Width, desc->Height, desc->Format,
                                                       D3DMULTISAMPLE_NONE, 0, FALSE, &resolved, NULL)) ||
            FAILED(IDirect3DDevice9_StretchRect(d, backbuffer, NULL, resolved, NULL, D3DTEXF_NONE))) {
            say("capture: could not resolve the multisampled back buffer");
            if (resolved) IDirect3DSurface9_Release(resolved);
            return;
        }
        source = resolved;
    }
    D3DLOCKED_RECT locked;
    if (SUCCEEDED(IDirect3DDevice9_CreateOffscreenPlainSurface(d, desc->Width, desc->Height, desc->Format,
                                                               D3DPOOL_SYSTEMMEM, &copy, NULL)) &&
        SUCCEEDED(IDirect3DDevice9_GetRenderTargetData(d, source, copy)) &&
        SUCCEEDED(IDirect3DSurface9_LockRect(copy, &locked, NULL, D3DLOCK_READONLY))) {
        snprintf(path, sizeof path, "%s\\capture.bmp", g_dir);
        FILE *f = fopen(path, "wb");
        if (f) {
            DWORD row = desc->Width * 4, image = row * desc->Height;
            BITMAPFILEHEADER fh = {0};
            BITMAPINFOHEADER ih = {0};
            fh.bfType = 0x4D42;
            fh.bfOffBits = sizeof fh + sizeof ih;
            fh.bfSize = fh.bfOffBits + image;
            ih.biSize = sizeof ih;
            ih.biWidth = (LONG)desc->Width;
            ih.biHeight = -(LONG)desc->Height; /* top-down */
            ih.biPlanes = 1;
            ih.biBitCount = 32;
            ih.biCompression = BI_RGB;
            fwrite(&fh, sizeof fh, 1, f);
            fwrite(&ih, sizeof ih, 1, f);
            for (UINT y = 0; y < desc->Height; y++) fwrite((BYTE *)locked.pBits + y * locked.Pitch, row, 1, f);
            fclose(f);
            say("captured %ux%u to capture.bmp", desc->Width, desc->Height);
        }
        IDirect3DSurface9_UnlockRect(copy);
    } else {
        say("capture failed");
    }
    if (copy) IDirect3DSurface9_Release(copy);
    if (resolved) IDirect3DSurface9_Release(resolved);
}

static void overlay(IDirect3DDevice9 *d) {
    paste_drive();
    promptbar_drive();
    ks_poll();
    int focused = game_has_focus();
    if (focused) {
        if (key_pressed(VK_F8)) g_visible = !g_visible;
        if (key_pressed(VK_F7)) {
            char path[MAX_PATH];
            g_mph = !g_mph;
            snprintf(path, sizeof path, "%s\\overlay.ini", g_dir);
            WritePrivateProfileStringA("overlay", "units", g_mph ? "mph" : "kmh", path);
        }
        if (key_pressed(VK_F9)) g_zoom = (g_zoom + 1) % 5;
        if (key_pressed(VK_F10)) g_debug = !g_debug;
        if (g_debug && key_pressed(VK_F11)) g_fov_mode = (g_fov_mode + 1) % 4;
        if (!g_paste_count && key_pressed('V') && (GetAsyncKeyState(VK_CONTROL) & 0x8000) &&
            !race_active_now())
            paste_clipboard();
    }
    if (!g_visible) return;

    IDirect3DSurface9 *backbuffer = NULL;
    if (FAILED(IDirect3DDevice9_GetBackBuffer(d, 0, 0, D3DBACKBUFFER_TYPE_MONO, &backbuffer))) return;
    D3DSURFACE_DESC desc;
    IDirect3DSurface9_GetDesc(backbuffer, &desc);
    if (g_frames++ == 0) say("first frame: %ux%u", desc.Width, desc.Height);
    /* The throwaway device's vtable may not be the game's (fullscreen: it
       falls back to a reference device), so hook Reset on the device that
       presents. */
    if ((*(void ***)d)[16] != (void *)hook_reset) {
        static int reset_logged;
        static ULONGLONG reset_last_try;
        ULONGLONG now = GetTickCount64();
        /* The slot can read unhooked on every frame (alternating
           device vtables): re-hooking is a few VirtualProtects, so
           throttle attempts — at an uncapped present rate (game
           unfocused) per-frame attempts pegged a core (2026-12-12). */
        if (now - reset_last_try >= 250) {
            reset_last_try = now;
            hook_reset_slot(*(void ***)d);
            if (!reset_logged) {
                reset_logged = 1;
                say("hooked Reset on the game's device (vtable %p)", (void *)*(void ***)d);
            }
        }
    }
    /* Unfocused, the present rate can be uncapped: skip all drawing
       work then (settings/graph file IO included). Capture below
       still runs — it snapshots the game's own frame. */
    if (focused) {
    if (g_frames % 30 == 1) read_settings();
    if (g_frames % 60 == 1) read_track_graph();
    ensure_texture(d);
    build((float)desc.Width, (float)desc.Height);

    IDirect3DStateBlock9 *saved = NULL;
    if (FAILED(IDirect3DDevice9_CreateStateBlock(d, D3DSBT_ALL, &saved))) {
        IDirect3DSurface9_Release(backbuffer);
        return;
    }
    IDirect3DSurface9 *targets[4] = {0};
    for (DWORD i = 0; i < 4; i++) {
        if (FAILED(IDirect3DDevice9_GetRenderTarget(d, i, &targets[i]))) targets[i] = NULL;
        if (i) IDirect3DDevice9_SetRenderTarget(d, i, NULL);
    }
    IDirect3DDevice9_SetRenderTarget(d, 0, backbuffer);
    if (SUCCEEDED(IDirect3DDevice9_BeginScene(d))) {
        setup_states(d);
        flush(d, L_WORLD, 0);
        flush(d, L_BG, 0);
        if (!draw_map_offscreen(d, backbuffer)) flush(d, L_MAP, 0);
        flush(d, L_FG, 0);
        flush(d, L_TEXT, 1);
        IDirect3DDevice9_EndScene(d);
    }
    for (DWORD i = 0; i < 4; i++) {
        if (i == 0 || targets[i]) IDirect3DDevice9_SetRenderTarget(d, i, targets[i]);
        if (targets[i]) IDirect3DSurface9_Release(targets[i]);
    }
    IDirect3DStateBlock9_Apply(saved);
    IDirect3DStateBlock9_Release(saved);
    }
    capture(d, backbuffer, &desc);
    IDirect3DSurface9_Release(backbuffer);
}

/* ---- Hooking Present ----------------------------------------------------- */

typedef HRESULT(WINAPI *PresentFn)(IDirect3DDevice9 *, const RECT *, const RECT *, HWND,
                                   const RGNDATA *);
static PresentFn g_present;
static volatile LONG g_inflight, g_unloading;
static BYTE *g_hotpatched;     /* the hooked function, if hot-patched */
static BYTE *g_chained;        /* a jmp another hook put at Present's start, now aimed at ours */
static LONG g_chained_old;     /* its old displacement */
static BYTE g_original[7];     /* the padding and mov edi, edi it replaced */
static void **g_vtable_slot;   /* else the vtable entry */
static void *g_vtable_old;

static HRESULT WINAPI hook_present(IDirect3DDevice9 *d, const RECT *src, const RECT *dst,
                                   HWND window, const RGNDATA *dirty) {
    InterlockedIncrement(&g_inflight);
    if (g_release_rt) release_map_rt();
    if (!g_unloading && !g_failed && !g_release_rt) {
        __try {
            overlay(d);
        } __except (EXCEPTION_EXECUTE_HANDLER) {
            g_failed = 1;
            say("overlay raised 0x%08lx; drawing stopped", GetExceptionCode());
        }
    }
    HRESULT result = g_present(d, src, dst, window, dirty);
    InterlockedDecrement(&g_inflight);
    return result;
}

typedef HRESULT(WINAPI *ResetFn)(IDirect3DDevice9 *, D3DPRESENT_PARAMETERS *);
static ResetFn g_reset;
static void **g_reset_slot;
static HRESULT WINAPI hook_reset(IDirect3DDevice9 *d, D3DPRESENT_PARAMETERS *pp) {
    release_map_rt(); /* a default-pool resource left alive makes Reset fail */
    return g_reset(d, pp);
}

static void hook_reset_slot(void **vtable) {
    DWORD old;
    if (vtable[16] == (void *)hook_reset) return;
    if (g_reset_slot && VirtualProtect(g_reset_slot, 4, PAGE_READWRITE, &old)) {
        InterlockedExchangePointer(g_reset_slot, (void *)g_reset);
        VirtualProtect(g_reset_slot, 4, old, &old);
        g_reset_slot = NULL;
    }
    if (!VirtualProtect(&vtable[16], 4, PAGE_READWRITE, &old)) {
        say("could not hook Reset: the map is drawn without its fade");
        g_release_rt = 1;
        return;
    }
    g_reset = (ResetFn)vtable[16];
    g_reset_slot = &vtable[16];
    InterlockedExchangePointer(&vtable[16], (void *)hook_reset);
    VirtualProtect(&vtable[16], 4, old, &old);
}

static int hook(void **vtable) {
    BYTE *f = (BYTE *)vtable[17];
    DWORD old;
    int padded = 1;
    for (int i = 1; i <= 5; i++) padded &= f[-i] == 0x90 || f[-i] == 0xCC;
    /* Older copies of this DLL left their jmp in the padding; it is unused. */
    if (f[-5] == 0xE9) padded = 1;
    if (f[0] == 0x8B && f[1] == 0xFF && padded &&
        VirtualProtect(f - 5, 7, PAGE_EXECUTE_READWRITE, &old)) {
        /* Hot-patch: jmp hook in the padding, then a short jmp back onto it. */
        g_present = (PresentFn)(f + 2);
        memcpy(g_original, f - 5, 7);
        if (g_original[0] == 0xE9) memset(g_original, 0xCC, 5);
        f[-5] = 0xE9;
        *(LONG *)(f - 4) = (LONG)((BYTE *)hook_present - f);
        *(volatile WORD *)f = 0xF9EB;
        VirtualProtect(f - 5, 7, old, &old);
        FlushInstructionCache(GetCurrentProcess(), f - 5, 7);
        g_hotpatched = f;
        say("hot-patched Present at %p", f);
        return 1;
    }
    if (f[0] == 0xE9 && VirtualProtect(f, 5, PAGE_EXECUTE_READWRITE, &old)) {
        /* Another hook (an overlay) jumps away from Present's start: aim its
           jmp at ours and call on into its target, so both keep working. */
        g_chained_old = *(LONG *)(f + 1);
        g_present = (PresentFn)(f + 5 + g_chained_old);
        InterlockedExchange((volatile LONG *)(f + 1), (LONG)((BYTE *)hook_present - (f + 5)));
        VirtualProtect(f, 5, old, &old);
        FlushInstructionCache(GetCurrentProcess(), f, 5);
        g_chained = f;
        say("Present at %p already jumps to %p (another hook): chained in front of it", f, (void *)g_present);
        return 1;
    }
    say("Present at %p starts %02x %02x %02x: patching the vtable instead", f, f[0], f[1], f[2]);
    if (!VirtualProtect(&vtable[17], 4, PAGE_READWRITE, &old)) return 0;
    g_present = (PresentFn)f;
    g_vtable_old = f;
    g_vtable_slot = &vtable[17];
    InterlockedExchangePointer(&vtable[17], (void *)hook_present);
    VirtualProtect(&vtable[17], 4, old, &old);
    return 1;
}

static void unhook(void) {
    DWORD old;
    pb_hook_remove();
    if (g_chained && VirtualProtect(g_chained, 5, PAGE_EXECUTE_READWRITE, &old)) {
        InterlockedExchange((volatile LONG *)(g_chained + 1), g_chained_old);
        VirtualProtect(g_chained, 5, old, &old);
        FlushInstructionCache(GetCurrentProcess(), g_chained, 5);
        g_chained = NULL;
    }
    if (g_reset_slot && VirtualProtect(g_reset_slot, 4, PAGE_READWRITE, &old)) {
        InterlockedExchangePointer(g_reset_slot, (void *)g_reset);
        VirtualProtect(g_reset_slot, 4, old, &old);
        g_reset_slot = NULL;
    }
    if (g_hotpatched && VirtualProtect(g_hotpatched - 5, 7, PAGE_EXECUTE_READWRITE, &old)) {
        *(volatile WORD *)g_hotpatched = 0xFF8B; /* mov edi, edi, first */
        memcpy(g_hotpatched - 5, g_original, 5);
        VirtualProtect(g_hotpatched - 5, 7, old, &old);
        FlushInstructionCache(GetCurrentProcess(), g_hotpatched - 5, 7);
        g_hotpatched = NULL;
    }
    if (g_vtable_slot && VirtualProtect(g_vtable_slot, 4, PAGE_READWRITE, &old)) {
        InterlockedExchangePointer(g_vtable_slot, g_vtable_old);
        VirtualProtect(g_vtable_slot, 4, old, &old);
        g_vtable_slot = NULL;
    }
}

/* A throwaway device gives the address of Present; the game's device shares it. */
static DWORD WINAPI install(LPVOID unused) {
    (void)unused;
    load_font();
    want_game_font();
    load_track();
    HWND window = CreateWindowExA(0, "STATIC", "overlay", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, NULL,
                                  NULL, NULL, NULL);
    IDirect3D9 *d3d = Direct3DCreate9(D3D_SDK_VERSION);
    IDirect3DDevice9 *device = NULL;
    if (d3d && window) {
        D3DPRESENT_PARAMETERS pp;
        memset(&pp, 0, sizeof pp);
        pp.Windowed = TRUE;
        pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
        pp.BackBufferFormat = D3DFMT_UNKNOWN;
        pp.BackBufferWidth = pp.BackBufferHeight = 64;
        pp.hDeviceWindow = window;
        static const D3DDEVTYPE types[] = {D3DDEVTYPE_HAL, D3DDEVTYPE_NULLREF};
        for (int i = 0; i < 2 && !device; i++) {
            HRESULT hr = IDirect3D9_CreateDevice(d3d, D3DADAPTER_DEFAULT, types[i], window,
                                                 D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &device);
            if (FAILED(hr)) {
                say("CreateDevice(type %d) failed: 0x%08lx", (int)types[i], hr);
                device = NULL;
            }
        }
    }
    if (device) {
        if (!hook(*(void ***)device)) say("could not hook Present");
        else hook_reset_slot(*(void ***)device);
        IDirect3DDevice9_Release(device);
    }
    if (d3d) IDirect3D9_Release(d3d);
    if (window) DestroyWindow(window);
    return 0;
}

BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved) {
    if (reason == DLL_PROCESS_ATTACH) {
        g_module = instance;
        DisableThreadLibraryCalls(instance);
        GetModuleFileNameA(instance, g_dir, MAX_PATH);
        char *slash = strrchr(g_dir, '\\');
        if (slash) *slash = 0;
        char path[MAX_PATH];
        snprintf(path, sizeof path, "%s\\overlay.log", g_dir);
        g_log = fopen(path, "a");
        say("loaded into pid %lu", GetCurrentProcessId());
        HANDLE thread = CreateThread(NULL, 0, install, NULL, 0, NULL);
        if (thread) CloseHandle(thread);
    } else if (reason == DLL_PROCESS_DETACH && reserved == NULL) {
        /* FreeLibrary (eject.exe): restore Present and let calls in flight leave. */
        g_release_rt = 1; /* the next frame releases the map's render target */
        for (int i = 0; i < 100 && g_map_rt; i++) Sleep(10);
        if (g_map_rt) say("map render target not released (no frame drawn): a Reset will fail");
        g_unloading = 1;
        unhook();
        for (int i = 0; i < 400 && g_inflight; i++) Sleep(5);
        Sleep(50);
        say("unloaded (%ld frames drawn)", g_frames);
        if (g_log) fclose(g_log);
    }
    return TRUE;
}
