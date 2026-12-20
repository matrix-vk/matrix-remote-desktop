"""Exercise the production capture and control adapters on an isolated GNOME display."""

import os
import subprocess
import sys
import time
from pathlib import Path

import gi

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "desktop" / "ubuntu"))
from client import FRAME_BYTES, HEIGHT, WIDTH, Gdk, GLib, Gst, Gtk, Portal, capture_pipeline


def children(node):
    yield node
    for index in range(node.childCount):
        child = node.getChildAtIndex(index)
        if child:
            yield from children(child)


def consent():
    # Use the actual portal dialog in the disposable display. The test never saves a grant.
    import pyatspi

    deadline = time.monotonic() + 20
    delivered = False
    toggle_requested = False
    dialog_widgets = []
    try:
        while time.monotonic() < deadline:
            desktop = pyatspi.Registry.getDesktop(0)
            for app in desktop:
                for window in app:
                    if window.name != "Remote Desktop":
                        continue
                    widgets = list(children(window))
                    switches = []
                    for widget in widgets:
                        try:
                            action = widget.queryAction()
                        except NotImplementedError:
                            continue
                        if (action.nActions and action.getName(0) == "toggle"
                                and widget.getState().contains(pyatspi.STATE_VISIBLE)
                                and "clipboard" not in widget.name.casefold()):
                            switches.append((widget, action))
                    if len(switches) != 1 or not switches[0][0].getState().contains(pyatspi.STATE_CHECKED):
                        dialog_widgets = [(widget.getRoleName(), widget.name) for widget in widgets if widget.name]
                        if len(switches) == 1 and not toggle_requested:
                            toggle_requested = switches[0][1].doAction(0)
                        continue
                    for widget in widgets:
                        if (widget.name == "Share" and widget.getRoleName() == "push button"
                                and widget.getState().contains(pyatspi.STATE_SENSITIVE)):
                            delivered = widget.queryAction().doAction(0)
                            if delivered:
                                return
            time.sleep(0.2)
    finally:
        if not delivered:
            print(f"The GNOME screen-sharing dialog did not accept consent. Widgets: {dialog_widgets}", file=sys.stderr)
            raise SystemExit(1)


def wait_for(predicate, message):
    context = GLib.MainContext.default()
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        while context.pending():
            context.iteration(False)
        if predicate():
            return
        time.sleep(0.02)
    raise RuntimeError(message)


def require_disposable_display():
    if (os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted"
            or os.environ.get("WAYLAND_DISPLAY") != "mrd-acceptance"):
        raise RuntimeError("This check requires the disposable Wayland display created by the workflow.")


def check():
    gi.require_foreign("cairo")
    Gst.init(None)
    window = Gtk.Window(title="Matrix Wayland acceptance fixture")
    surface = Gtk.DrawingArea()
    surface.set_can_focus(True)
    window.add(surface)
    window.fullscreen()
    events = {"move": False, "click": False, "key": False}
    pointer_events = []

    def paint(_widget, context):
        context.set_source_rgb(0.75, 0.125, 0.5)
        context.paint()

    def move(_widget, event):
        pointer_events.append(("move", event.x, event.y))
        events["move"] |= abs(event.x - 360) < 8 and abs(event.y - 280) < 8

    def click(_widget, event):
        pointer_events.append(("click", event.x, event.y))
        events["click"] |= event.button == 1 and abs(event.x - 320) < 8 and abs(event.y - 240) < 8

    def key(_widget, event):
        events["key"] = Gdk.keyval_to_unicode(event.keyval) == ord("m")

    surface.add_events(Gdk.EventMask.POINTER_MOTION_MASK | Gdk.EventMask.BUTTON_PRESS_MASK)
    surface.connect("draw", paint)
    surface.connect("motion-notify-event", move)
    surface.connect("button-press-event", click)
    surface.connect("key-press-event", key)
    window.show_all()
    window.present()
    surface.grab_focus()
    wait_for(lambda: surface.get_allocated_width() == 1280 and surface.get_allocated_height() == 720,
             "The fixture did not map full-screen on the test monitor.")

    portal = Portal(True, lambda: None)
    pipeline = None
    approver = subprocess.Popen([sys.executable, "-u", __file__, "--consent"])
    approval_timer = None

    def cancel_if_approver_failed():
        nonlocal approval_timer
        result = approver.poll()
        if result is None:
            return True
        approval_timer = None
        if result != 0:
            portal.close()
        return False

    try:
        approval_timer = GLib.timeout_add(200, cancel_if_approver_failed)
        portal.start()
        print("The GNOME dialog granted screen sharing and control.")
        if tuple(portal.logical_size) != (1280, 720):
            raise RuntimeError(f"Unexpected test monitor size: {portal.logical_size}")
        pipeline = capture_pipeline(portal)
        if pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            raise RuntimeError("The portal's PipeWire stream could not start.")
        sink = pipeline.get_by_name("frames")
        bus = pipeline.get_bus()
        last_color = None

        def captured_fixture():
            nonlocal last_color
            failure = bus.pop_filtered(Gst.MessageType.ERROR)
            if failure:
                error, details = failure.parse_error()
                raise RuntimeError(f"PipeWire test stream failed: {error.message} ({details})")
            sample = sink.emit("try-pull-sample", 0)
            if not sample:
                return False
            buffer = sample.get_buffer()
            if buffer.get_size() != FRAME_BYTES:
                raise RuntimeError("Unexpected captured frame size.")
            blue, green, red, _padding = buffer.extract_dup((200 * WIDTH + 300) * 4, 4)
            last_color = (red, green, blue)
            return 110 <= blue <= 145 and 15 <= green <= 50 and 170 <= red <= 210

        try:
            wait_for(captured_fixture, "The real PipeWire stream did not show the fixture's color.")
        except RuntimeError:
            print(f"Last fixture pixel RGB: {last_color}", file=sys.stderr)
            raise
        print("The PipeWire stream contains the expected fixture pixels.")
        rectangle = (0, 0, WIDTH, HEIGHT)
        window.hide()
        wait_for(lambda: not window.get_mapped(), "The fixture could not unmap before initializing the virtual seat.")
        portal.input({"kind": 3, "character": ord("m")}, rectangle)
        portal.input({"kind": 1, "x": 40, "y": 45}, rectangle)
        window.show_all()
        window.present()
        surface.grab_focus()
        wait_for(window.is_active, "The fixture did not take focus after initializing the virtual seat.")
        # Mutter can focus a mapped window before the opening animation finishes scaling it.
        settled_at = time.monotonic() + 1
        wait_for(lambda: time.monotonic() >= settled_at, "The test window did not finish opening.")
        events["key"] = False
        portal.input({"kind": 2, "x": 160, "y": 120}, rectangle)
        wait_for(lambda: events["click"], "The fixture did not receive the native click.")
        portal.input({"kind": 1, "x": 180, "y": 140}, rectangle)
        wait_for(lambda: events["move"], "The cursor did not move to the expected fixture point.")
        portal.input({"kind": 3, "character": ord("m")}, rectangle)
        wait_for(lambda: events["key"], "The fixture did not receive the native key.")
        print("GNOME Wayland captured the expected pixels and delivered motion, click, and key events.")
    except RuntimeError:
        print(f"Fixture pointer events: {pointer_events[-8:]}; active: {window.is_active()}", file=sys.stderr)
        raise
    finally:
        if approval_timer is not None:
            GLib.source_remove(approval_timer)
        if approver.poll() is None:
            approver.terminate()
        approver.wait(timeout=5)
        if pipeline is not None:
            pipeline.set_state(Gst.State.NULL)
        portal.close()
        window.destroy()


if __name__ == "__main__":
    require_disposable_display()
    if sys.argv[1:] == ["--consent"]:
        consent()
    else:
        check()
