// Built on demand by voxl-input. Numbers are Linux evdev codes (input-event-codes.h).
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include "fake-input.h"

static struct org_kde_kwin_fake_input *device;

static void global(void *data, struct wl_registry *registry, uint32_t id,
                   const char *name, uint32_t version) {
    if (strcmp(name, org_kde_kwin_fake_input_interface.name) == 0 && version >= 4)
        device = wl_registry_bind(registry, id, &org_kde_kwin_fake_input_interface, 4);
}

static void removed(void *data, struct wl_registry *registry, uint32_t id) {}

static void usage(void) {
    fprintf(stderr, "voxl-input [move X Y | click BTN | scroll Y | key CODE | down CODE | up CODE | wait MS] ...\n");
    exit(2);
}

static int number(char *value) {
    char *end;
    long n = strtol(value, &end, 10);
    if (end == value || *end || n < -65535 || n > 65535)
        usage();
    return n;
}

int main(int argc, char **argv) {
    struct wl_display *display = wl_display_connect("voxl-test");
    if (!display)
        return 1;
    struct wl_registry *registry = wl_display_get_registry(display);
    const struct wl_registry_listener listener = {global, removed};
    wl_registry_add_listener(registry, &listener, NULL);
    if (wl_display_roundtrip(display) < 0 || !device) {
        fprintf(stderr, "KWin fake input is unavailable\n");
        return 1;
    }
    org_kde_kwin_fake_input_authenticate(device, "voxl", "client tests");
    if (argc == 1)
        usage();
    for (int i = 1; i < argc;) {
        char *action = argv[i++];
        if (i == argc)
            usage();
        int n = number(argv[i++]);
        if (!strcmp(action, "move") && i < argc)
            org_kde_kwin_fake_input_pointer_motion_absolute(device, wl_fixed_from_int(n),
                                                            wl_fixed_from_int(number(argv[i++])));
        else if (!strcmp(action, "scroll"))
            org_kde_kwin_fake_input_axis(device, WL_POINTER_AXIS_VERTICAL_SCROLL, wl_fixed_from_int(n));
        else if (!strcmp(action, "click")) {
            org_kde_kwin_fake_input_button(device, n, 1);
            org_kde_kwin_fake_input_button(device, n, 0);
        } else if (!strcmp(action, "key")) {
            org_kde_kwin_fake_input_keyboard_key(device, n, 1);
            org_kde_kwin_fake_input_keyboard_key(device, n, 0);
        } else if (!strcmp(action, "down") || !strcmp(action, "up"))
            org_kde_kwin_fake_input_keyboard_key(device, n, !strcmp(action, "down"));
        else if (!strcmp(action, "wait") && n >= 0)
            usleep(n * 1000);
        else
            usage();
        if (wl_display_roundtrip(display) < 0)
            return 1;
    }
    wl_display_disconnect(display);
}
