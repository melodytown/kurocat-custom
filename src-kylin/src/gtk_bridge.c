/*
 * Native GTK3 + WebKitGTK-4.0 (libsoup2) bridge for KuroCat on KylinOS V10 SP1 / Ubuntu 20.04.
 *
 * Strictly uses GTK >= 3.22, GLib >= 2.56, WebKitGTK-4.0 >= 2.22 C APIs so the resulting binary
 * runs out-of-the-box on glibc 2.31 + libwebkit2gtk-4.0-37 (2.28.1 .. 2.50+) without libsoup3.
 */

#include <cairo/cairo.h>
#include <dlfcn.h>
#include <gdk/gdk.h>
#include <gtk/gtk.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <webkit2/webkit2.h>

typedef void (*KuroDispatchFn)(void *user_data);
typedef int32_t (*KuroWindowEventFn)(const char *label, int32_t event_kind);
typedef void (*KuroTrayActionFn)(const char *item_id);

enum {
    KURO_WIN_EVENT_FOCUS_OUT = 1,
    KURO_WIN_EVENT_CLOSE_REQUESTED = 2,
};

enum {
    KURO_INPUT_REGION_FULL = 0,
    KURO_INPUT_REGION_EMPTY = 1,
    KURO_INPUT_REGION_RECTS = 2,
};

enum {
    KURO_TRAY_ITEM_NORMAL = 0,
    KURO_TRAY_ITEM_CHECK = 1,
    KURO_TRAY_ITEM_SEPARATOR = 2,
    KURO_TRAY_ITEM_SUBMENU_START = 3,
    KURO_TRAY_ITEM_SUBMENU_END = 4,
};

typedef struct {
    int32_t kind;
    const char *id;
    const char *label;
    int32_t checked;
    int32_t enabled;
} KuroTrayMenuItemDesc;

typedef struct {
    int32_t x;
    int32_t y;
    int32_t w;
    int32_t h;
    int32_t work_x;
    int32_t work_y;
    int32_t work_w;
    int32_t work_h;
    int32_t scale_factor;
    int32_t is_primary;
} KuroMonitorInfo;

typedef struct {
    int32_t x;
    int32_t y;
    int32_t w;
    int32_t h;
    int32_t scale_factor;
    int32_t visible;
} KuroWindowGeom;

typedef struct {
    cairo_surface_t *current;
    int32_t cap_w;
    int32_t cap_h;
    int32_t cap_scale;
    gboolean capturing;
    gboolean invalidated;
    gboolean presenting;
    GtkWidget *webview;
} SnapshotClearState;

typedef struct {
    char *label;
    GtkWidget *window;
    GtkWidget *webview;
    gboolean transparent;
    gboolean resizable;
    SnapshotClearState *snapshot_state;
} KuroWindowHandle;

static pthread_t g_gtk_main_tid;
static gboolean g_gtk_initialized = FALSE;
static KuroWindowEventFn g_window_event_cb = NULL;
static KuroTrayActionFn g_tray_action_cb = NULL;

/* =========================================================================
 * Thread dispatch helper
 * ========================================================================= */

typedef struct {
    KuroDispatchFn fn;
    void *user_data;
} DispatchPayload;

static gboolean on_idle_dispatch(gpointer raw) {
    DispatchPayload *p = (DispatchPayload *)raw;
    if (p) {
        KuroDispatchFn fn = p->fn;
        void *ud = p->user_data;
        free(p);
        if (fn) {
            fn(ud);
        }
    }
    return G_SOURCE_REMOVE;
}

int32_t kuro_gtk_init(KuroWindowEventFn win_cb, KuroTrayActionFn tray_cb) {
    g_window_event_cb = win_cb;
    g_tray_action_cb = tray_cb;
    int argc = 0;
    char **argv = NULL;
    if (!gtk_init_check(&argc, &argv)) {
        return 0;
    }
    g_gtk_main_tid = pthread_self();
    g_gtk_initialized = TRUE;
    return 1;
}

int32_t kuro_gtk_is_main_thread(void) {
    if (!g_gtk_initialized) {
        return 1;
    }
    return pthread_equal(pthread_self(), g_gtk_main_tid) ? 1 : 0;
}

void kuro_gtk_dispatch(KuroDispatchFn fn, void *user_data) {
    if (!fn) {
        return;
    }
    if (kuro_gtk_is_main_thread()) {
        fn(user_data);
        return;
    }
    DispatchPayload *p = (DispatchPayload *)malloc(sizeof(DispatchPayload));
    if (!p) {
        return;
    }
    p->fn = fn;
    p->user_data = user_data;
    g_idle_add_full(G_PRIORITY_HIGH_IDLE, on_idle_dispatch, p, NULL);
}

void kuro_gtk_run_main(void) {
    if (g_gtk_initialized) {
        gtk_main();
    }
}

void kuro_gtk_quit_main(void) {
    if (g_gtk_initialized) {
        gtk_main_quit();
    }
}

void kuro_webkit_version(uint32_t *maj, uint32_t *min, uint32_t *mic) {
    if (maj) *maj = webkit_get_major_version();
    if (min) *min = webkit_get_minor_version();
    if (mic) *mic = webkit_get_micro_version();
}

/* =========================================================================
 * Optional WebKitGTK 2.46.0 - 2.52.5 transparent ghosting workaround
 * ========================================================================= */

static gboolean should_enable_snapshot_clear_c(void) {
    const char *env = getenv("KUROCAT_LINUX_SNAPSHOT_CLEAR");
    if (env && env[0] != '\0') {
        if (strcmp(env, "0") == 0 || strcasecmp(env, "false") == 0 || strcasecmp(env, "off") == 0) {
            return FALSE;
        }
        if (strcmp(env, "1") == 0 || strcasecmp(env, "true") == 0 || strcasecmp(env, "on") == 0) {
            return TRUE;
        }
    }
    guint maj = webkit_get_major_version();
    guint min = webkit_get_minor_version();
    guint mic = webkit_get_micro_version();
    if (maj != 2) {
        return FALSE;
    }
    if (min < 46 || min > 52) {
        return FALSE;
    }
    if (min == 52 && mic >= 6) {
        return FALSE;
    }
    return TRUE;
}

static gboolean surface_has_visible_pixels(cairo_surface_t *surf) {
    if (!surf || cairo_surface_get_type(surf) != CAIRO_SURFACE_TYPE_IMAGE) {
        return FALSE;
    }
    int w = cairo_image_surface_get_width(surf);
    int h = cairo_image_surface_get_height(surf);
    int stride = cairo_image_surface_get_stride(surf);
    unsigned char *data = cairo_image_surface_get_data(surf);
    if (!data || w < 1 || h < 1 || stride < 4) {
        return FALSE;
    }
    size_t total = (size_t)stride * (size_t)h;
    size_t mid = (total / 2) & ~(size_t)7;
    for (size_t i = mid; i + 8 <= total; i += 8) {
        uint64_t v;
        memcpy(&v, data + i, 8);
        if (v != 0) return TRUE;
    }
    for (size_t i = 0; i < mid; i += 8) {
        if (i + 8 <= mid) {
            uint64_t v;
            memcpy(&v, data + i, 8);
            if (v != 0) return TRUE;
        }
    }
    for (size_t i = total & ~(size_t)7; i < total; i++) {
        if (data[i] != 0) return TRUE;
    }
    return FALSE;
}

static void start_snapshot_capture(SnapshotClearState *st);

static void on_snapshot_ready(GObject *source, GAsyncResult *res, gpointer user_data) {
    SnapshotClearState *st = (SnapshotClearState *)user_data;
    GError *err = NULL;
    cairo_surface_t *surf = webkit_web_view_get_snapshot_finish(WEBKIT_WEB_VIEW(source), res, &err);
    if (err) {
        g_error_free(err);
    }
    if (!st || !st->webview || !GTK_IS_WIDGET(st->webview)) {
        if (surf) cairo_surface_destroy(surf);
        return;
    }
    st->capturing = FALSE;
    gboolean invalidated = st->invalidated;
    st->invalidated = FALSE;

    if (!gtk_widget_get_mapped(st->webview) || !gtk_widget_get_visible(st->webview)) {
        if (surf) cairo_surface_destroy(surf);
        if (st->current) {
            cairo_surface_destroy(st->current);
            st->current = NULL;
        }
        return;
    }

    int cur_w = gtk_widget_get_allocated_width(st->webview);
    int cur_h = gtk_widget_get_allocated_height(st->webview);
    int cur_s = gtk_widget_get_scale_factor(st->webview);
    if (cur_w != st->cap_w || cur_h != st->cap_h || cur_s != st->cap_scale) {
        if (surf) cairo_surface_destroy(surf);
        if (st->current) {
            cairo_surface_destroy(st->current);
            st->current = NULL;
        }
        if (cur_w >= 1 && cur_h >= 1) {
            start_snapshot_capture(st);
        }
        return;
    }

    if (surf && cairo_surface_get_type(surf) == CAIRO_SURFACE_TYPE_IMAGE) {
        int iw = cairo_image_surface_get_width(surf);
        int ih = cairo_image_surface_get_height(surf);
        if (iw >= 1 && ih >= 1 && surface_has_visible_pixels(surf)) {
            cairo_surface_set_device_scale(surf, (double)iw / (double)cur_w, (double)ih / (double)cur_h);
            if (st->current) {
                cairo_surface_destroy(st->current);
            }
            st->current = surf;
            st->presenting = TRUE;
            gtk_widget_queue_draw(st->webview);
            if (invalidated) {
                start_snapshot_capture(st);
            }
            return;
        }
        cairo_surface_destroy(surf);
    } else if (surf) {
        cairo_surface_destroy(surf);
    }

    if (st->current) {
        cairo_surface_destroy(st->current);
        st->current = NULL;
        st->presenting = TRUE;
        gtk_widget_queue_draw(st->webview);
    }
    if (invalidated) {
        start_snapshot_capture(st);
    }
}

static void start_snapshot_capture(SnapshotClearState *st) {
    if (!st || !st->webview) return;
    int w = gtk_widget_get_allocated_width(st->webview);
    int h = gtk_widget_get_allocated_height(st->webview);
    if (w < 1 || h < 1) return;
    st->cap_w = w;
    st->cap_h = h;
    st->cap_scale = gtk_widget_get_scale_factor(st->webview);
    st->capturing = TRUE;
    webkit_web_view_get_snapshot(
        WEBKIT_WEB_VIEW(st->webview),
        WEBKIT_SNAPSHOT_REGION_VISIBLE,
        WEBKIT_SNAPSHOT_OPTIONS_TRANSPARENT_BACKGROUND,
        NULL,
        on_snapshot_ready,
        st
    );
}

static gboolean on_webview_draw_before(GtkWidget *widget, cairo_t *cr, gpointer user_data) {
    SnapshotClearState *st = (SnapshotClearState *)user_data;
    if (!st || !gtk_widget_get_mapped(widget) || !gtk_widget_get_visible(widget)) {
        return FALSE;
    }
    if (st->presenting) {
        st->presenting = FALSE;
    } else if (st->capturing) {
        st->invalidated = TRUE;
    } else {
        start_snapshot_capture(st);
    }
    return FALSE;
}

static gboolean on_webview_draw_after(GtkWidget *widget, cairo_t *cr, gpointer user_data) {
    SnapshotClearState *st = (SnapshotClearState *)user_data;
    if (!st || !st->current || !gtk_widget_get_mapped(widget) || !gtk_widget_get_visible(widget)) {
        return FALSE;
    }
    int w = gtk_widget_get_allocated_width(widget);
    int h = gtk_widget_get_allocated_height(widget);
    int s = gtk_widget_get_scale_factor(widget);
    if (w != st->cap_w || h != st->cap_h || s != st->cap_scale) {
        return FALSE;
    }
    cairo_save(cr);
    cairo_set_operator(cr, CAIRO_OPERATOR_SOURCE);
    cairo_set_source_surface(cr, st->current, 0.0, 0.0);
    cairo_paint(cr);
    cairo_restore(cr);
    return FALSE;
}

/* =========================================================================
 * Window & WebView management
 * ========================================================================= */

static gboolean on_window_transparent_draw(GtkWidget *widget, cairo_t *cr, gpointer user_data) {
    cairo_save(cr);
    cairo_set_source_rgba(cr, 0.0, 0.0, 0.0, 0.0);
    cairo_set_operator(cr, CAIRO_OPERATOR_SOURCE);
    cairo_paint(cr);
    cairo_restore(cr);
    return FALSE;
}

static gboolean on_webkit_context_menu(
    WebKitWebView *wv,
    WebKitContextMenu *menu,
    GdkEvent *event,
    WebKitHitTestResult *hit,
    gpointer user_data
) {
    /* Suppress WebKitGTK's default browser context menu so KuroCat's JS contextmenu handles it. */
    return TRUE;
}

static gboolean on_window_focus_out(GtkWidget *widget, GdkEventFocus *event, gpointer user_data) {
    KuroWindowHandle *h = (KuroWindowHandle *)user_data;
    if (h && g_window_event_cb) {
        g_window_event_cb(h->label, KURO_WIN_EVENT_FOCUS_OUT);
    }
    return FALSE;
}

static gboolean on_window_delete_event(GtkWidget *widget, GdkEvent *event, gpointer user_data) {
    KuroWindowHandle *h = (KuroWindowHandle *)user_data;
    if (h && g_window_event_cb) {
        int32_t prevent = g_window_event_cb(h->label, KURO_WIN_EVENT_CLOSE_REQUESTED);
        if (prevent != 0) {
            return TRUE;
        }
    }
    return FALSE;
}

void *kuro_win_create(
    const char *label,
    const char *title,
    const char *url,
    const char *init_script,
    const char *icon_path,
    int32_t width,
    int32_t height,
    int32_t decorated,
    int32_t resizable,
    int32_t transparent,
    int32_t always_on_top,
    int32_t skip_taskbar,
    int32_t accept_focus,
    int32_t initial_visible
) {
    if (!g_gtk_initialized) {
        return NULL;
    }

    KuroWindowHandle *h = (KuroWindowHandle *)calloc(1, sizeof(KuroWindowHandle));
    if (!h) {
        return NULL;
    }
    h->label = strdup(label ? label : "main");
    h->transparent = transparent ? TRUE : FALSE;
    h->resizable = resizable ? TRUE : FALSE;

    GtkWidget *win = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    h->window = win;

    if (transparent) {
        GdkScreen *screen = gtk_widget_get_screen(win);
        if (screen) {
            GdkVisual *visual = gdk_screen_get_rgba_visual(screen);
            if (visual) {
                gtk_widget_set_visual(win, visual);
            }
        }
        gtk_widget_set_app_paintable(win, TRUE);
        g_signal_connect(win, "draw", G_CALLBACK(on_window_transparent_draw), NULL);
    }

    gtk_window_set_title(GTK_WINDOW(win), title ? title : "KuroCat");
    gtk_window_set_decorated(GTK_WINDOW(win), decorated ? TRUE : FALSE);
    gtk_window_set_resizable(GTK_WINDOW(win), resizable ? TRUE : FALSE);
    gtk_window_set_keep_above(GTK_WINDOW(win), always_on_top ? TRUE : FALSE);
    gtk_window_set_skip_taskbar_hint(GTK_WINDOW(win), skip_taskbar ? TRUE : FALSE);
    gtk_window_set_skip_pager_hint(GTK_WINDOW(win), skip_taskbar ? TRUE : FALSE);
    gtk_window_set_accept_focus(GTK_WINDOW(win), accept_focus ? TRUE : FALSE);

    if (skip_taskbar && !decorated) {
        /* Utility hint keeps floating overlay windows out of UKUI/KWin Alt-Tab and taskbar while allowing drag. */
        gtk_window_set_type_hint(GTK_WINDOW(win), GDK_WINDOW_TYPE_HINT_UTILITY);
    }
    if (icon_path && icon_path[0] != '\0') {
        gtk_window_set_icon_from_file(GTK_WINDOW(win), icon_path, NULL);
    }

    int init_w = width > 1 ? width : 420;
    int init_h = height > 1 ? height : 440;
    gtk_window_set_default_size(GTK_WINDOW(win), init_w, init_h);
    if (!resizable) {
        gtk_widget_set_size_request(win, init_w, init_h);
    }

    WebKitUserContentManager *ucm = webkit_user_content_manager_new();
    if (init_script && init_script[0] != '\0') {
        WebKitUserScript *script = webkit_user_script_new(
            init_script,
            WEBKIT_USER_CONTENT_INJECT_ALL_FRAMES,
            WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START,
            NULL,
            NULL
        );
        webkit_user_content_manager_add_script(ucm, script);
        webkit_user_script_unref(script);
    }

    GtkWidget *wv = webkit_web_view_new_with_user_content_manager(ucm);
    g_object_unref(ucm);
    h->webview = wv;

    if (transparent) {
        GdkRGBA bg = {0.0, 0.0, 0.0, 0.0};
        webkit_web_view_set_background_color(WEBKIT_WEB_VIEW(wv), &bg);
    }

    WebKitSettings *settings = webkit_web_view_get_settings(WEBKIT_WEB_VIEW(wv));
    if (settings) {
        webkit_settings_set_enable_javascript(settings, TRUE);
        webkit_settings_set_enable_webgl(settings, TRUE);
        webkit_settings_set_media_playback_requires_user_gesture(settings, FALSE);
        webkit_settings_set_enable_page_cache(settings, FALSE);

        const char *sw = getenv("KUROCAT_SOFTWARE_RENDER");
        if (sw && (strcmp(sw, "1") == 0 || strcasecmp(sw, "true") == 0)) {
            webkit_settings_set_hardware_acceleration_policy(
                settings,
                WEBKIT_HARDWARE_ACCELERATION_POLICY_NEVER
            );
        } else {
            webkit_settings_set_hardware_acceleration_policy(
                settings,
                WEBKIT_HARDWARE_ACCELERATION_POLICY_ON_DEMAND
            );
        }

        const char *devtools = getenv("KUROCAT_DEVTOOLS");
        if (devtools && strcmp(devtools, "1") == 0) {
            webkit_settings_set_enable_developer_extras(settings, TRUE);
            webkit_settings_set_enable_write_console_messages_to_stdout(settings, TRUE);
        }
    }

    g_signal_connect(wv, "context-menu", G_CALLBACK(on_webkit_context_menu), NULL);

    if (transparent && should_enable_snapshot_clear_c()) {
        SnapshotClearState *st = (SnapshotClearState *)calloc(1, sizeof(SnapshotClearState));
        if (st) {
            st->webview = wv;
            h->snapshot_state = st;
            g_signal_connect(wv, "draw", G_CALLBACK(on_webview_draw_before), st);
            g_signal_connect_after(wv, "draw", G_CALLBACK(on_webview_draw_after), st);
        }
    }

    gtk_container_add(GTK_CONTAINER(win), wv);

    g_signal_connect(win, "focus-out-event", G_CALLBACK(on_window_focus_out), h);
    g_signal_connect(win, "delete-event", G_CALLBACK(on_window_delete_event), h);

    if (url && url[0] != '\0') {
        webkit_web_view_load_uri(WEBKIT_WEB_VIEW(wv), url);
    }

    gtk_widget_show(wv);
    if (initial_visible) {
        gtk_widget_show(win);
    }

    return h;
}

void kuro_win_destroy(void *raw) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h) return;
    if (h->snapshot_state) {
        if (h->snapshot_state->current) {
            cairo_surface_destroy(h->snapshot_state->current);
            h->snapshot_state->current = NULL;
        }
        h->snapshot_state->webview = NULL;
    }
    if (h->window && GTK_IS_WIDGET(h->window)) {
        gtk_widget_destroy(h->window);
        h->window = NULL;
    }
    if (h->snapshot_state) {
        free(h->snapshot_state);
        h->snapshot_state = NULL;
    }
    free(h->label);
    free(h);
}

void kuro_win_show(void *raw) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    gtk_widget_show(h->window);
}

void kuro_win_hide(void *raw) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    gtk_widget_hide(h->window);
}

void kuro_win_focus(void *raw) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    gtk_window_present_with_time(GTK_WINDOW(h->window), GDK_CURRENT_TIME);
}

void kuro_win_set_always_on_top(void *raw, int32_t on_top) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    gtk_window_set_keep_above(GTK_WINDOW(h->window), on_top ? TRUE : FALSE);
}

void kuro_win_set_opacity(void *raw, double opacity) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    if (opacity < 0.2) opacity = 0.2;
    if (opacity > 1.0) opacity = 1.0;
    gtk_widget_set_opacity(h->window, opacity);
}

void kuro_win_set_pos_phys(void *raw, int32_t px, int32_t py) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    int sf = gtk_widget_get_scale_factor(h->window);
    if (sf < 1) sf = 1;
    gtk_window_move(GTK_WINDOW(h->window), px / sf, py / sf);
}

void kuro_win_set_size_logical(void *raw, int32_t lw, int32_t lh) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    if (lw < 1) lw = 1;
    if (lh < 1) lh = 1;
    if (!h->resizable) {
        gtk_widget_set_size_request(h->window, lw, lh);
    }
    gtk_window_resize(GTK_WINDOW(h->window), lw, lh);
}

void kuro_win_set_size_phys(void *raw, int32_t pw, int32_t ph) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    int sf = gtk_widget_get_scale_factor(h->window);
    if (sf < 1) sf = 1;
    int lw = (pw + sf / 2) / sf;
    int lh = (ph + sf / 2) / sf;
    kuro_win_set_size_logical(raw, lw, lh);
}

void kuro_win_get_geom(void *raw, KuroWindowGeom *out) {
    if (!out) return;
    memset(out, 0, sizeof(*out));
    out->scale_factor = 1;
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    int sf = gtk_widget_get_scale_factor(h->window);
    if (sf < 1) sf = 1;
    int lx = 0, ly = 0, lw = 0, lh = 0;
    gtk_window_get_position(GTK_WINDOW(h->window), &lx, &ly);
    gtk_window_get_size(GTK_WINDOW(h->window), &lw, &lh);
    out->x = lx * sf;
    out->y = ly * sf;
    out->w = lw * sf;
    out->h = lh * sf;
    out->scale_factor = sf;
    out->visible = gtk_widget_get_visible(h->window) ? 1 : 0;
}

void kuro_win_begin_drag(void *raw) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    GdkDisplay *display = gdk_display_get_default();
    if (!display) return;
    GdkSeat *seat = gdk_display_get_default_seat(display);
    if (!seat) return;
    GdkDevice *pointer = gdk_seat_get_pointer(seat);
    if (!pointer) return;
    gint rx = 0, ry = 0;
    gdk_device_get_position(pointer, NULL, &rx, &ry);
    gtk_window_begin_move_drag(GTK_WINDOW(h->window), 1, rx, ry, GDK_CURRENT_TIME);
}

void kuro_win_set_input_region(void *raw, int32_t mode, const int32_t *rects_xywh, int32_t count) {
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (!h || !h->window) return;
    GdkWindow *gdk_win = gtk_widget_get_window(h->window);

    if (mode == KURO_INPUT_REGION_FULL) {
        gtk_widget_input_shape_combine_region(h->window, NULL);
        if (gdk_win) {
            int aw = gtk_widget_get_allocated_width(h->window);
            int ah = gtk_widget_get_allocated_height(h->window);
            cairo_rectangle_int_t full_rect = {0, 0, aw > 1 ? aw : 1, ah > 1 ? ah : 1};
            cairo_region_t *full = cairo_region_create_rectangle(&full_rect);
            gdk_window_input_shape_combine_region(gdk_win, full, 0, 0);
            cairo_region_destroy(full);
        }
        return;
    }

    if (mode == KURO_INPUT_REGION_EMPTY || !rects_xywh || count <= 0) {
        cairo_region_t *empty = cairo_region_create();
        gtk_widget_input_shape_combine_region(h->window, empty);
        if (gdk_win) {
            gdk_window_input_shape_combine_region(gdk_win, empty, 0, 0);
        }
        cairo_region_destroy(empty);
        return;
    }

    cairo_rectangle_int_t *crects = (cairo_rectangle_int_t *)calloc((size_t)count, sizeof(cairo_rectangle_int_t));
    if (!crects) return;
    int valid = 0;
    for (int32_t i = 0; i < count; i++) {
        int32_t x = rects_xywh[i * 4 + 0];
        int32_t y = rects_xywh[i * 4 + 1];
        int32_t w = rects_xywh[i * 4 + 2];
        int32_t h_px = rects_xywh[i * 4 + 3];
        if (w > 0 && h_px > 0) {
            crects[valid].x = x;
            crects[valid].y = y;
            crects[valid].width = w;
            crects[valid].height = h_px;
            valid++;
        }
    }
    cairo_region_t *region = valid > 0
        ? cairo_region_create_rectangles(crects, valid)
        : cairo_region_create();
    free(crects);

    gtk_widget_input_shape_combine_region(h->window, region);
    if (gdk_win) {
        gdk_window_input_shape_combine_region(gdk_win, region, 0, 0);
    }
    cairo_region_destroy(region);
}

/* =========================================================================
 * Monitor enumeration (physical pixel coordinates matching X11 XQueryPointer)
 * ========================================================================= */

static void fill_monitor_info(GdkMonitor *mon, KuroMonitorInfo *out) {
    GdkRectangle geo = {0, 0, 1920, 1080};
    GdkRectangle work = {0, 0, 1920, 1080};
    gdk_monitor_get_geometry(mon, &geo);
    gdk_monitor_get_workarea(mon, &work);
    int sf = gdk_monitor_get_scale_factor(mon);
    if (sf < 1) sf = 1;
    out->x = geo.x * sf;
    out->y = geo.y * sf;
    out->w = geo.width * sf;
    out->h = geo.height * sf;
    out->work_x = work.x * sf;
    out->work_y = work.y * sf;
    out->work_w = work.width * sf;
    out->work_h = work.height * sf;
    out->scale_factor = sf;
    out->is_primary = gdk_monitor_is_primary(mon) ? 1 : 0;
}

int32_t kuro_get_monitors(KuroMonitorInfo *out, int32_t max_count) {
    if (!out || max_count <= 0) return 0;
    GdkDisplay *display = gdk_display_get_default();
    if (!display) return 0;
    int n = gdk_display_get_n_monitors(display);
    if (n > max_count) n = max_count;
    int written = 0;
    for (int i = 0; i < n; i++) {
        GdkMonitor *mon = gdk_display_get_monitor(display, i);
        if (mon) {
            fill_monitor_info(mon, &out[written++]);
        }
    }
    return written;
}

int32_t kuro_win_get_current_monitor(void *raw, KuroMonitorInfo *out) {
    if (!out) return 0;
    GdkDisplay *display = gdk_display_get_default();
    if (!display) return 0;
    GdkMonitor *mon = NULL;
    KuroWindowHandle *h = (KuroWindowHandle *)raw;
    if (h && h->window) {
        GdkWindow *gdk_win = gtk_widget_get_window(h->window);
        if (gdk_win) {
            mon = gdk_display_get_monitor_at_window(display, gdk_win);
        }
    }
    if (!mon) {
        mon = gdk_display_get_primary_monitor(display);
    }
    if (!mon && gdk_display_get_n_monitors(display) > 0) {
        mon = gdk_display_get_monitor(display, 0);
    }
    if (!mon) return 0;
    fill_monitor_info(mon, out);
    return 1;
}

/* =========================================================================
 * 3-tier System Tray:
 *   1) libappindicator3.so.1  (pre-installed in KylinOS V10 SP1 main repo!)
 *   2) libayatana-appindicator3.so.1 (Ubuntu / Debian)
 *   3) GtkStatusIcon (built into GTK3, zero extra library dependencies)
 * ========================================================================= */

typedef void *(*AppIndNewWithPathFn)(const char *, const char *, int, const char *);
typedef void *(*AppIndNewFn)(const char *, const char *, int);
typedef void (*AppIndSetStatusFn)(void *, int);
typedef void (*AppIndSetTitleFn)(void *, const char *);
typedef void (*AppIndSetMenuFn)(void *, GtkMenu *);
typedef void (*AppIndSetIconFullFn)(void *, const char *, const char *);

static void *g_appind_dl = NULL;
static void *g_appind = NULL;
static AppIndSetMenuFn g_appind_set_menu = NULL;
static AppIndSetTitleFn g_appind_set_title = NULL;
static GtkStatusIcon *g_status_icon = NULL;
static GtkWidget *g_tray_menu = NULL;

static void on_tray_menu_item_activate(GtkMenuItem *item, gpointer user_data) {
    const char *id = (const char *)g_object_get_data(G_OBJECT(item), "kuro-item-id");
    if (id && g_tray_action_cb) {
        g_tray_action_cb(id);
    }
}

static void on_status_icon_popup(GtkStatusIcon *icon, guint button, guint activate_time, gpointer user_data) {
    if (g_tray_menu) {
        gtk_menu_popup_at_pointer(GTK_MENU(g_tray_menu), NULL);
    }
}

static void on_status_icon_activate(GtkStatusIcon *icon, gpointer user_data) {
    if (g_tray_action_cb) {
        g_tray_action_cb("toggle_visible");
    }
}

int32_t kuro_tray_init(const char *icon_dir, const char *icon_name, const char *icon_file_path, const char *tooltip) {
    if (!g_gtk_initialized) return 0;

    const char *libs[2] = {
        "libappindicator3.so.1",
        "libayatana-appindicator3.so.1",
    };
    for (int i = 0; i < 2; i++) {
        void *dl = dlopen(libs[i], RTLD_LAZY);
        if (!dl) continue;
        AppIndNewWithPathFn fn_new_path = (AppIndNewWithPathFn)dlsym(dl, "app_indicator_new_with_path");
        AppIndNewFn fn_new = (AppIndNewFn)dlsym(dl, "app_indicator_new");
        AppIndSetStatusFn fn_status = (AppIndSetStatusFn)dlsym(dl, "app_indicator_set_status");
        AppIndSetMenuFn fn_menu = (AppIndSetMenuFn)dlsym(dl, "app_indicator_set_menu");
        AppIndSetTitleFn fn_title = (AppIndSetTitleFn)dlsym(dl, "app_indicator_set_title");
        AppIndSetIconFullFn fn_icon_full = (AppIndSetIconFullFn)dlsym(dl, "app_indicator_set_icon_full");
        if ((fn_new_path || fn_new) && fn_status && fn_menu) {
            void *ind = fn_new_path
                ? fn_new_path("kurocat-pet", icon_name, 0 /* APPLICATION_STATUS */, icon_dir)
                : fn_new("kurocat-pet", icon_file_path, 0);
            if (ind) {
                if (fn_icon_full && icon_name) {
                    fn_icon_full(ind, icon_name, tooltip ? tooltip : "KuroCat");
                }
                if (fn_title && tooltip) {
                    fn_title(ind, tooltip);
                }
                fn_status(ind, 1 /* APP_INDICATOR_STATUS_ACTIVE */);
                g_appind_dl = dl;
                g_appind = ind;
                g_appind_set_menu = fn_menu;
                g_appind_set_title = fn_title;
                fprintf(stderr, "[kurocat-kylin] tray backend: %s\n", libs[i]);
                return 1;
            }
        }
        dlclose(dl);
    }

    /* Universal fallback: GtkStatusIcon built into libgtk-3-0 (zero extra deps) */
    if (icon_file_path && icon_file_path[0] != '\0') {
        g_status_icon = gtk_status_icon_new_from_file(icon_file_path);
    } else {
        g_status_icon = gtk_status_icon_new_from_icon_name("applications-other");
    }
    if (g_status_icon) {
        gtk_status_icon_set_tooltip_text(g_status_icon, tooltip ? tooltip : "KuroCat");
        gtk_status_icon_set_visible(g_status_icon, TRUE);
        g_signal_connect(g_status_icon, "popup-menu", G_CALLBACK(on_status_icon_popup), NULL);
        g_signal_connect(g_status_icon, "activate", G_CALLBACK(on_status_icon_activate), NULL);
        fprintf(stderr, "[kurocat-kylin] tray backend: GtkStatusIcon fallback\n");
        return 1;
    }
    return 0;
}

void kuro_tray_set_menu(const KuroTrayMenuItemDesc *items, int32_t count, const char *tooltip) {
    if (!g_gtk_initialized) return;

    GtkWidget *root = gtk_menu_new();
    GtkWidget *stack[8];
    int depth = 0;
    stack[0] = root;

    for (int32_t i = 0; i < count; i++) {
        const KuroTrayMenuItemDesc *d = &items[i];
        GtkWidget *parent = stack[depth];

        if (d->kind == KURO_TRAY_ITEM_SEPARATOR) {
            GtkWidget *sep = gtk_separator_menu_item_new();
            gtk_menu_shell_append(GTK_MENU_SHELL(parent), sep);
        } else if (d->kind == KURO_TRAY_ITEM_SUBMENU_START) {
            GtkWidget *sub_item = gtk_menu_item_new_with_label(d->label ? d->label : "");
            GtkWidget *sub_menu = gtk_menu_new();
            gtk_menu_item_set_submenu(GTK_MENU_ITEM(sub_item), sub_menu);
            gtk_menu_shell_append(GTK_MENU_SHELL(parent), sub_item);
            if (depth + 1 < 8) {
                stack[++depth] = sub_menu;
            }
        } else if (d->kind == KURO_TRAY_ITEM_SUBMENU_END) {
            if (depth > 0) {
                depth--;
            }
        } else if (d->kind == KURO_TRAY_ITEM_CHECK) {
            GtkWidget *chk = gtk_check_menu_item_new_with_label(d->label ? d->label : "");
            gtk_check_menu_item_set_active(GTK_CHECK_MENU_ITEM(chk), d->checked ? TRUE : FALSE);
            gtk_widget_set_sensitive(chk, d->enabled ? TRUE : FALSE);
            if (d->id) {
                g_object_set_data_full(G_OBJECT(chk), "kuro-item-id", strdup(d->id), free);
                g_signal_connect(chk, "activate", G_CALLBACK(on_tray_menu_item_activate), NULL);
            }
            gtk_menu_shell_append(GTK_MENU_SHELL(parent), chk);
        } else {
            GtkWidget *mi = gtk_menu_item_new_with_label(d->label ? d->label : "");
            gtk_widget_set_sensitive(mi, d->enabled ? TRUE : FALSE);
            if (d->id) {
                g_object_set_data_full(G_OBJECT(mi), "kuro-item-id", strdup(d->id), free);
                g_signal_connect(mi, "activate", G_CALLBACK(on_tray_menu_item_activate), NULL);
            }
            gtk_menu_shell_append(GTK_MENU_SHELL(parent), mi);
        }
    }

    gtk_widget_show_all(root);
    g_object_ref_sink(root);

    if (g_appind && g_appind_set_menu) {
        if (g_appind_set_title && tooltip) {
            g_appind_set_title(g_appind, tooltip);
        }
        g_appind_set_menu(g_appind, GTK_MENU(root));
    }
    if (g_status_icon && tooltip) {
        gtk_status_icon_set_tooltip_text(g_status_icon, tooltip);
    }

    if (g_tray_menu && g_tray_menu != root) {
        if (!g_appind && GTK_IS_WIDGET(g_tray_menu)) {
            gtk_widget_destroy(g_tray_menu);
        }
        g_object_unref(g_tray_menu);
    }
    g_tray_menu = root;
}
