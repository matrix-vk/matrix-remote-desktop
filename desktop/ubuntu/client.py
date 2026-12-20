"""Ubuntu native session controls and the GNOME desktop portal adapter."""

import json
import os
import queue
import struct
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("Gst", "1.0")
from gi.repository import Gdk, GdkPixbuf, Gio, GLib, Gst, Gtk


BUS = "org.freedesktop.portal.Desktop"
PATH = "/org/freedesktop/portal/desktop"
SCREENCAST = "org.freedesktop.portal.ScreenCast"
REMOTE = "org.freedesktop.portal.RemoteDesktop"
SESSION = "org.freedesktop.portal.Session"
REQUEST = "org.freedesktop.portal.Request"
WIDTH, HEIGHT = 640, 360
FRAME_BYTES = WIDTH * HEIGHT * 4


def capture_pipeline(portal):
    return Gst.parse_launch(
        f"pipewiresrc name=capture fd={portal.fd} path={portal.node} ! "
        "videoconvert ! videoscale add-borders=true ! videorate drop-only=true ! "
        f"video/x-raw,format=BGRx,width={WIDTH},height={HEIGHT},pixel-aspect-ratio=1/1,framerate=6/1 ! "
        "appsink name=frames max-buffers=1 drop=true sync=false"
    )


class Portal:
    def __init__(self, control, on_closed):
        self.control = control
        self.on_closed = on_closed
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.handle = None
        self.closed = None
        self.fd = None
        self.node = None
        self.logical_size = None
        self.pending = None
        self.cancelled = False

    def call(self, interface, method, signature, arguments, path=PATH, timeout=1500):
        return self.bus.call_sync(
            BUS, path, interface, method, GLib.Variant(signature, arguments),
            None, Gio.DBusCallFlags.NONE, timeout, None,
        )

    def request(self, interface, method, signature, arguments, options):
        token = "mrd" + uuid.uuid4().hex
        options["handle_token"] = GLib.Variant("s", token)
        sender = self.bus.get_unique_name()[1:].replace(".", "_")
        expected = f"{PATH}/request/{sender}/{token}"
        loop = GLib.MainLoop()
        response = []

        def returned(_bus, _sender, _path, _interface, _signal, parameters):
            response.append(parameters.unpack())
            loop.quit()

        def expire():
            nonlocal timer
            timer = None
            loop.quit()
            return False

        subscription = self.bus.signal_subscribe(
            BUS, REQUEST, "Response", expected, None, Gio.DBusSignalFlags.NONE, returned,
        )
        timer = None
        try:
            (handle,) = self.call(interface, method, signature, (*arguments, options)).unpack()
            self.pending = (handle, loop)
            if handle != expected:
                raise RuntimeError("The desktop portal did not supply the expected request handle.")
            timer = GLib.timeout_add_seconds(60, expire)
            if not response:
                loop.run()
            if not response:
                if self.cancelled:
                    raise RuntimeError("Desktop sharing was cancelled.")
                raise RuntimeError("Desktop sharing approval timed out.")
            status, values = response[0]
            if status != 0:
                raise RuntimeError("Desktop sharing was not approved.")
            self.pending = None
            return values
        finally:
            self.cancel_request()
            if timer is not None:
                GLib.source_remove(timer)
            self.bus.signal_unsubscribe(subscription)

    def start(self):
        interface = REMOTE if self.control else SCREENCAST
        session = self.request(interface, "CreateSession", "(a{sv})", (), {
            "session_handle_token": GLib.Variant("s", "mrd" + uuid.uuid4().hex),
        })
        self.handle = session["session_handle"]
        self.closed = self.bus.signal_subscribe(
            BUS, SESSION, "Closed", self.handle, None, Gio.DBusSignalFlags.NONE,
            lambda *_: self.on_closed(),
        )
        if self.control:
            self.request(REMOTE, "SelectDevices", "(oa{sv})", (self.handle,), {
                "types": GLib.Variant("u", 3),
            })
        self.request(SCREENCAST, "SelectSources", "(oa{sv})", (self.handle,), {
            "types": GLib.Variant("u", 1),
            "multiple": GLib.Variant("b", False),
        })
        result = self.request(interface, "Start", "(osa{sv})", (self.handle, ""), {})
        if self.control and result.get("devices", 0) & 3 != 3:
            raise RuntimeError("The portal did not grant both keyboard and pointer control.")
        streams = result.get("streams", [])
        if len(streams) != 1:
            raise RuntimeError("Select exactly one display in the desktop sharing dialog.")
        self.node, properties = streams[0]
        logical = properties.get("size")
        if logical and len(logical) == 2 and all(value > 0 for value in logical):
            self.logical_size = logical
        if self.control and not self.logical_size:
            raise RuntimeError("The portal did not provide pointer coordinates for the selected display.")
        result, fd_list = self.bus.call_with_unix_fd_list_sync(
            BUS, PATH, SCREENCAST, "OpenPipeWireRemote", GLib.Variant("(oa{sv})", (self.handle, {})),
            GLib.VariantType.new("(h)"), Gio.DBusCallFlags.NONE, 2000, None, None,
        )
        (index,) = result.unpack()
        self.fd = fd_list.get(index)

    def input(self, event, rectangle):
        if not self.control or not self.handle or not rectangle:
            return
        kind = event["kind"]
        if kind == 3:
            value = event["character"]
            key = Gdk.KEY_Return if value == 10 else Gdk.KEY_BackSpace if value == 8 else Gdk.unicode_to_keyval(value)
            if key:
                self.pulse("NotifyKeyboardKeysym", key)
            return
        left, top, width, height = rectangle
        x, y = event["x"] - left, event["y"] - top
        if not (0 <= x < width and 0 <= y < height):
            return
        logical_width, logical_height = self.logical_size
        self.call(REMOTE, "NotifyPointerMotionAbsolute", "(oa{sv}udd)", (
            self.handle, {}, self.node, x * logical_width / width, y * logical_height / height,
        ), timeout=350)
        if kind == 2:
            self.pulse("NotifyPointerButton", 272)

    def pulse(self, method, code):
        try:
            self.call(REMOTE, method, "(oa{sv}iu)", (self.handle, {}, code, 1), timeout=350)
        finally:
            self.call(REMOTE, method, "(oa{sv}iu)", (self.handle, {}, code, 0), timeout=350)

    def cancel_request(self):
        if self.pending is None:
            return
        (handle, loop), self.pending = self.pending, None
        loop.quit()
        try:
            self.call(REQUEST, "Close", "()", (), path=handle)
        except GLib.Error:
            pass

    def close(self):
        self.cancelled = True
        self.cancel_request()
        if self.closed is not None:
            self.bus.signal_unsubscribe(self.closed)
            self.closed = None
        if self.handle:
            handle, self.handle = self.handle, None
            try:
                self.call(SESSION, "Close", "()", (), path=handle)
            except GLib.Error:
                pass
        if self.fd is not None:
            fd, self.fd = self.fd, None
            os.close(fd)


class Stream:
    def __init__(self, binary, binding, event, portal, host_window, on_close):
        self.host = event["screen_sender"]
        self.control = event["screen_control"]
        self.portal = portal
        self.host_window = host_window
        self.on_close = on_close
        self.closed = False
        self.pipeline = None
        self.rectangle = None
        self.dimensions = None
        self.timer = None
        self.viewer = None
        self.image = None
        self.last_move = 0
        self.last_frame = time.monotonic()
        self.latest_frame = None
        self.ready = False
        self.output = queue.Queue(2)
        self.deliveries = threading.BoundedSemaphore(2)
        self.process = subprocess.Popen([str(binary), "--screen-worker"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        configuration = {"binding": binding, "ticket": event["screen_ticket"], "sender": self.host, "control": self.control}
        try:
            self.process.stdin.write(json.dumps(configuration).encode() + b"\n")
            self.process.stdin.flush()
        except OSError:
            if self.process.poll() is None:
                self.process.terminate()
            threading.Thread(target=self.process.wait, daemon=True).start()
            raise
        threading.Thread(target=self.reader, daemon=True).start()
        threading.Thread(target=self.writer, daemon=True).start()

    def reader(self):
        try:
            while header := self.process.stdout.read(4):
                if len(header) != 4:
                    break
                size = struct.unpack("<I", header)[0]
                if size > FRAME_BYTES:
                    break
                payload = self.process.stdout.read(size)
                if len(payload) != size:
                    break
                self.deliveries.acquire()
                if self.closed:
                    return
                GLib.idle_add(self.consume, payload)
        finally:
            GLib.idle_add(self.close)

    def writer(self):
        try:
            while True:
                payload = self.output.get()
                if self.closed:
                    return
                self.process.stdin.write(struct.pack("<I", len(payload)) + payload)
                self.process.stdin.flush()
        except OSError:
            GLib.idle_add(self.close)

    def send(self, payload):
        try:
            self.output.put_nowait(payload)
        except queue.Full:
            pass

    def consume(self, payload):
        try:
            if self.closed:
                return
            if not payload and not self.ready:
                self.ready = True
                if self.host:
                    self.capture()
                else:
                    self.show()
            elif self.host and self.control and not self.host_window.is_active():
                self.portal.input(json.loads(payload), self.rectangle)
            elif not self.host and len(payload) == FRAME_BYTES and self.viewer:
                rgb = bytearray(WIDTH * HEIGHT * 3)
                rgb[0::3], rgb[1::3], rgb[2::3] = payload[2::4], payload[1::4], payload[0::4]
                image = GdkPixbuf.Pixbuf.new_from_bytes(GLib.Bytes.new(bytes(rgb)),
                    GdkPixbuf.Colorspace.RGB, False, 8, WIDTH, HEIGHT, WIDTH * 3)
                self.image.set_from_pixbuf(image)
        except (GLib.Error, RuntimeError, ValueError) as error:
            print(f"Desktop stream stopped: {error}", file=sys.stderr)
            self.close()
        finally:
            self.deliveries.release()

    def capture(self):
        self.pipeline = capture_pipeline(self.portal)
        bus = self.pipeline.get_bus()
        bus.add_signal_watch()
        bus.connect("message::error", self.capture_error)
        bus.connect("message::eos", lambda *_: self.close())
        if self.pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            raise RuntimeError("PipeWire could not start the selected display.")
        self.timer = GLib.timeout_add(160, self.capture_tick)

    def capture_error(self, _bus, message):
        error, _details = message.parse_error()
        print(f"Desktop capture stopped: {error.message}", file=sys.stderr)
        self.close()

    def capture_tick(self):
        if self.closed:
            return False
        sample = self.pipeline.get_by_name("frames").emit("try-pull-sample", 0)
        if not sample:
            age = time.monotonic() - self.last_frame
            if self.latest_frame is not None and age >= 2:
                # GNOME can stop producing buffers until the selected display changes.
                self.send(self.latest_frame)
                self.last_frame = time.monotonic()
            elif self.latest_frame is None and age > 8:
                self.timer = None
                self.close()
                return False
            return True
        caps = self.pipeline.get_by_name("capture").get_static_pad("src").get_current_caps()
        if not caps:
            return True
        source = caps.get_structure(0)
        size = (source.get_value("width"), source.get_value("height"))
        if any(value is None or value <= 0 for value in size) or (
            self.dimensions is not None and size != self.dimensions
        ):
            self.timer = None
            self.close()
            return False
        self.dimensions = size
        scale = min(WIDTH / size[0], HEIGHT / size[1])
        width, height = round(size[0] * scale), round(size[1] * scale)
        if self.control:
            logical_width, logical_height = self.portal.logical_size
            if abs(size[0] * logical_height - size[1] * logical_width) > max(size):
                self.timer = None
                self.close()
                return False
        self.rectangle = (WIDTH - width) // 2, (HEIGHT - height) // 2, width, height
        data = sample.get_buffer()
        if data.get_size() == FRAME_BYTES:
            self.latest_frame = data.extract_dup(0, FRAME_BYTES)
            self.last_frame = time.monotonic()
            self.send(self.latest_frame)
        return True

    def show(self):
        self.viewer = Gtk.Window(title="Matrix Remote Desktop · " + ("控制" if self.control else "仅查看"))
        self.viewer.set_resizable(False)
        viewer = Gtk.EventBox()
        viewer.set_size_request(WIDTH, HEIGHT)
        self.image = Gtk.Image()
        viewer.add(self.image)
        self.viewer.add(viewer)
        self.viewer.connect("destroy", lambda *_: self.close())
        if self.control:
            viewer.add_events(Gdk.EventMask.POINTER_MOTION_MASK | Gdk.EventMask.BUTTON_PRESS_MASK)
            viewer.connect("motion-notify-event", lambda _, event: self.pointer(event, 1))
            viewer.connect("button-press-event", lambda _, event: self.pointer(event, 2) if event.button == 1 else False)
            self.viewer.connect("key-press-event", self.key)
        self.viewer.show_all()

    def pointer(self, event, kind):
        if not self.viewer.is_active() or not (0 <= event.x < WIDTH and 0 <= event.y < HEIGHT):
            return False
        if kind == 1 and time.monotonic() - self.last_move < 0.05:
            return True
        self.last_move = time.monotonic()
        self.send(json.dumps({"kind": kind, "x": int(event.x), "y": int(event.y), "character": 0}).encode())
        return True

    def key(self, _widget, event):
        if event.keyval == Gdk.KEY_Escape:
            self.close()
            return True
        if not self.viewer.is_active() or event.state & (Gdk.ModifierType.CONTROL_MASK | Gdk.ModifierType.MOD1_MASK | Gdk.ModifierType.SUPER_MASK):
            return False
        text = {Gdk.KEY_BackSpace: 8, Gdk.KEY_Return: 10}.get(event.keyval, Gdk.keyval_to_unicode(event.keyval))
        if text:
            self.send(json.dumps({"kind": 3, "x": 0, "y": 0, "character": text}).encode())
        return bool(text)

    def close(self):
        if self.closed:
            return
        self.closed = True
        if self.timer is not None:
            GLib.source_remove(self.timer)
        if self.pipeline:
            self.pipeline.get_bus().remove_signal_watch()
            self.pipeline.set_state(Gst.State.NULL)
        if self.portal:
            self.portal.close()
        if self.process.poll() is None:
            self.process.terminate()
        threading.Thread(target=self.process.wait, daemon=True).start()
        try:
            self.output.put_nowait(b"")
        except queue.Full:
            pass
        if self.viewer:
            self.viewer.destroy()
        self.on_close()


class Client:
    def __init__(self, binding_path):
        self.binding = json.loads(binding_path.read_text(encoding="utf-8"))
        self.binary = Path(__file__).resolve().with_name("matrix-connect")
        self.request = ""
        self.portal = None
        self.media = None
        self.invitation = ""
        self.connected = False
        self.process = subprocess.Popen([str(self.binary), "--assist-screen-stdin"], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, text=True, encoding="utf-8")
        self.process.stdin.write(json.dumps(self.binding) + "\n")
        self.process.stdin.flush()
        self.window = Gtk.Window(title="Matrix Remote Desktop")
        self.window.set_border_width(16)
        self.window.set_default_size(480, 280)
        self.window.connect("destroy", self.quit)
        content = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=10)
        self.window.add(content)
        self.status = Gtk.Label(label="正在连接实例…", xalign=0)
        content.pack_start(self.status, False, False, 0)
        self.issue = Gtk.Button(label="生成邀请码")
        self.issue.connect("clicked", lambda *_: self.send(1))
        content.pack_start(self.issue, False, False, 0)
        self.code = Gtk.Entry(placeholder_text="8 位邀请码", max_length=8)
        self.password = Gtk.Entry(placeholder_text="8 位口令", max_length=8, visibility=False)
        self.join_button = Gtk.Button(label="输入邀请码连接")
        self.join_button.connect("clicked", self.join)
        for widget in [self.code, self.password, self.join_button]:
            content.pack_start(widget, False, False, 0)
        self.reveal = Gtk.CheckButton(label="显示本机邀请码和口令")
        self.reveal.connect("toggled", lambda button: self.invite_label.set_text(self.invitation if button.get_active() else ""))
        content.pack_start(self.reveal, False, False, 0)
        self.invite_label = Gtk.Label(xalign=0, selectable=True)
        content.pack_start(self.invite_label, False, False, 0)
        self.view_button = Gtk.Button(label="批准仅查看")
        self.control_button = Gtk.Button(label="批准键鼠控制")
        self.reject = Gtk.Button(label="拒绝")
        self.end = Gtk.Button(label="结束")
        self.view_button.connect("clicked", lambda *_: self.approve(False))
        self.control_button.connect("clicked", lambda *_: self.approve(True))
        self.reject.connect("clicked", lambda *_: self.send(4))
        self.end.connect("clicked", lambda *_: self.end_session())
        row = Gtk.Box(spacing=8)
        for button in [self.view_button, self.control_button, self.reject, self.end]:
            row.pack_start(button, False, False, 0)
        content.pack_start(row, False, False, 0)
        self.set_prompt(False)
        self.update_controls()
        self.window.show_all()
        threading.Thread(target=self.listen, daemon=True).start()

    def listen(self):
        for line in self.process.stdout:
            if line.startswith("MATRIX_ASSISTANCE "):
                GLib.idle_add(self.event, json.loads(line.split(" ", 1)[1]))
            elif line.strip() == "MATRIX_ASSISTANCE_READY":
                GLib.idle_add(self.ready)
            else:
                GLib.idle_add(self.status.set_text, line.strip())
        GLib.idle_add(self.lost)

    def ready(self):
        self.connected = True
        self.update_controls()

    def lost(self):
        self.connected = False
        self.end_session(False)
        self.status.set_text("信令连接已结束。")

    def send(self, action, code="", password=""):
        if self.process.poll() is not None:
            return
        command = {"action": action, "code": code, "password": password, "request_id": self.request}
        try:
            self.process.stdin.write(json.dumps(command) + "\n")
            self.process.stdin.flush()
        except OSError:
            self.lost()

    def join(self, *_):
        password = self.password.get_text()
        self.password.set_text("")
        self.send(2, self.code.get_text(), password)

    def set_prompt(self, enabled):
        for button in [self.view_button, self.control_button, self.reject]:
            button.set_sensitive(enabled)

    def update_controls(self):
        for widget in [self.issue, self.code, self.password, self.join_button, self.reveal]:
            widget.set_sensitive(self.connected and not self.request)
        self.end.set_sensitive(bool(self.request or self.invitation))

    def approve(self, control):
        self.set_prompt(False)
        requested = self.request
        portal = None
        try:
            portal = Portal(control, self.end_session)
            self.portal = portal
            portal.start()
        except (GLib.Error, RuntimeError) as error:
            if self.request == requested and self.portal is portal:
                self.end_session()
                self.status.set_text(str(error))
            return
        if self.request != requested or self.portal is not portal:
            portal.close()
            return
        self.send(6 if control else 3)

    def event(self, event):
        status = event["status"]
        if status == 1:
            self.invitation = f'{event["code"]}  /  {event["password"]}'
            self.reveal.set_active(False)
            self.invite_label.set_text("")
            self.status.set_text("邀请码已生成。")
            self.update_controls()
        elif status in (2, 3):
            self.request = event["request_id"]
            self.invitation = ""
            self.reveal.set_active(False)
            self.set_prompt(status == 3)
            self.update_controls()
            self.status.set_text("请确认对方身份后选择共享权限。" if status == 3 else "等待被控方确认。")
        elif status == 4:
            if not event.get("screen_ticket"):
                self.end_session()
                self.status.set_text("此连接无法建立画面通道。")
                return
            if event["screen_sender"] and not self.portal:
                self.end_session()
                return
            try:
                self.media = Stream(self.binary, self.binding, event, self.portal, self.window, self.stream_ended)
            except OSError as error:
                self.end_session()
                self.status.set_text(str(error))
                return
            self.status.set_text("共享中，请切换到要操作的应用。" if event["screen_sender"] and event["screen_control"]
                                 else "画面通道已建立。")
        elif status == 5:
            self.end_session(False)
            self.status.set_text("协助已结束。")
        elif status in (6, 7):
            self.status.set_text("邀请码不可用，或已有协助正在进行。")

    def stream_ended(self):
        if self.media:
            self.media = None
            self.end_session()
            self.status.set_text("画面通道已结束。")

    def end_session(self, notify=True):
        if notify:
            self.send(5)
        media, self.media = self.media, None
        portal, self.portal = self.portal, None
        if media:
            media.close()
        elif portal:
            portal.close()
        self.request = ""
        self.invitation = ""
        self.reveal.set_active(False)
        self.set_prompt(False)
        self.update_controls()

    def quit(self, *_):
        self.end_session()
        if self.process.poll() is None:
            self.process.terminate()
        Gtk.main_quit()


def native_capabilities():
    def property_mask(interface, name):
        try:
            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            result = bus.call_sync(BUS, PATH, "org.freedesktop.DBus.Properties", "Get",
                GLib.Variant("(ss)", (interface, name)), GLib.VariantType.new("(v)"),
                Gio.DBusCallFlags.NONE, 3000, None)
            return result.unpack()[0]
        except GLib.Error:
            return 0

    return {
        "wayland": bool(os.environ.get("WAYLAND_DISPLAY")),
        "pipewire_source": Gst.ElementFactory.find("pipewiresrc") is not None,
        "monitor_portal": bool(property_mask(SCREENCAST, "AvailableSourceTypes") & 1),
        "keyboard_and_pointer_portal": property_mask(REMOTE, "AvailableDeviceTypes") & 3 == 3,
    }


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Expected the instance binding file.")
    Gst.init(None)
    if sys.argv[1] == "--native-capabilities":
        print(json.dumps(native_capabilities()))
        sys.exit(0)
    client = Client(Path(sys.argv[1]))
    Gtk.main()
