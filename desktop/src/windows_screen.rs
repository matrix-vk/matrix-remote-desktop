use std::collections::VecDeque;
use std::io::IsTerminal;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use matrix_protocol::{
    AssistanceAction as Action, AssistanceCommand, AssistanceEvent, AssistanceStatus as Status,
    InstanceBinding, MAX_SCREEN_INPUT, SCREEN_FRAME_BYTES, SCREEN_HEIGHT, SCREEN_PATH,
    SCREEN_WIDTH, ScreenInput, ScreenInputKind,
};
use minifb::{InputCallback, Key, KeyRepeat, MouseButton, MouseMode, Window, WindowOptions};
use prost::Message as _;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{HANDLE, HWND, POINT},
    Graphics::Gdi::*,
    System::{
        StationsAndDesktops::*,
        Threading::{GetCurrentProcessId, GetCurrentThreadId},
    },
    UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

pub(crate) struct Terminal {
    invite_password: Arc<Mutex<Option<String>>>,
    stream: Option<JoinHandle<()>>,
    permission: Arc<Mutex<LocalPermission>>,
}

#[derive(Default)]
struct LocalPermission {
    pending: Option<Uuid>,
    target: Option<(Uuid, InputTarget)>,
}

struct InputTarget {
    window: usize,
    process: u32,
    primary: (i32, i32),
}

impl InputTarget {
    fn selected(terminal: HWND) -> Option<Self> {
        if !interactive_desktop() {
            return None;
        }
        let window = unsafe { GetForegroundWindow() };
        if window.is_null() || window == terminal {
            return None;
        }
        let process = window_process(window);
        if process == 0
            || process == window_process(terminal)
            || process == unsafe { GetCurrentProcessId() }
        {
            return None;
        }
        Some(Self {
            window: window as usize,
            process,
            primary: primary_size(),
        })
    }

    fn apply(&self, input: ScreenInput) {
        let window = self.window as HWND;
        if !input.is_valid()
            || !interactive_desktop()
            || self.primary != primary_size()
            || unsafe { GetForegroundWindow() } != window
            || window_process(window) != self.process
            || [VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
                .iter()
                .any(|key| unsafe { GetAsyncKeyState(i32::from(*key)) < 0 })
        {
            return;
        }
        let Ok(kind) = ScreenInputKind::try_from(input.kind) else {
            return;
        };
        if kind == ScreenInputKind::Character {
            type_character(input.character);
            return;
        }
        let (width, height) = self.primary;
        if width < 2 || height < 2 {
            return;
        }
        let (left, top, image_width, image_height) = image_rect(width, height);
        let (x, y) = (input.x as i32 - left, input.y as i32 - top);
        if x < 0 || y < 0 || x >= image_width || y >= image_height {
            return;
        }
        let screen_x = (i64::from(x) * i64::from(width) / i64::from(image_width)) as i32;
        let screen_y = (i64::from(y) * i64::from(height) / i64::from(image_height)) as i32;
        let at_pointer = unsafe {
            WindowFromPoint(POINT {
                x: screen_x,
                y: screen_y,
            })
        };
        if at_pointer.is_null() || unsafe { GetAncestor(at_pointer, GA_ROOT) } != window {
            return;
        }
        let absolute_x = (i64::from(screen_x) * 65_535 / i64::from(width - 1)) as i32;
        let absolute_y = (i64::from(screen_y) * 65_535 / i64::from(height - 1)) as i32;
        let movement = mouse_event(
            absolute_x,
            absolute_y,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
        );
        if kind == ScreenInputKind::Click {
            let release = mouse_event(0, 0, MOUSEEVENTF_LEFTUP);
            let events = [movement, mouse_event(0, 0, MOUSEEVENTF_LEFTDOWN), release];
            if send_input(&events) == 2 {
                send_input(&[release]);
            }
        } else {
            send_input(&[movement]);
        }
    }
}

fn window_process(window: HWND) -> u32 {
    let mut process = 0;
    if !window.is_null() {
        unsafe { GetWindowThreadProcessId(window, &mut process) };
    }
    process
}

fn send_input(events: &[INPUT]) -> u32 {
    unsafe {
        SendInput(
            events.len() as u32,
            events.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    }
}

fn mouse_event(dx: i32, dy: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn type_character(codepoint: u32) {
    let Some(character) = char::from_u32(codepoint) else {
        return;
    };
    let key = match character {
        '\n' => VK_RETURN,
        '\u{8}' => VK_BACK,
        _ => 0,
    };
    let mut text = [0; 2];
    let (units, flags) = if key == 0 {
        (character.encode_utf16(&mut text), KEYEVENTF_UNICODE)
    } else {
        (&mut text[..1], 0)
    };
    let mut events = Vec::with_capacity(4);
    for &mut unit in units {
        for state in [flags, flags | KEYEVENTF_KEYUP] {
            events.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: key,
                        wScan: unit,
                        dwFlags: state,
                        ..Default::default()
                    },
                },
            });
        }
    }
    let sent = send_input(&events) as usize;
    if sent % 2 == 1 {
        send_input(&events[sent..sent + 1]);
    }
}

impl Terminal {
    pub fn open() -> Option<(Self, mpsc::Receiver<AssistanceCommand>)> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        // Use physical pixels for both the GDI screen and the primary monitor metrics.
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let (outgoing, commands) = mpsc::channel(8);
        let invite_password = Arc::new(Mutex::new(None::<String>));
        let password_copy = invite_password.clone();
        let permission = Arc::new(Mutex::new(LocalPermission::default()));
        let approval = permission.clone();
        println!(
            "Commands: invite, reveal, join CODE, view REQUEST_ID, control REQUEST_ID, reject REQUEST_ID, end [REQUEST_ID]"
        );
        std::thread::spawn(move || {
            let mut lines = std::io::stdin().lines();
            while let Some(Ok(line)) = lines.next() {
                let mut words = line.split_whitespace();
                let mut command = AssistanceCommand::default();
                let action = match words.next() {
                    Some("invite") => Action::Create,
                    Some("reveal") => {
                        let password = password_copy.lock().unwrap();
                        if let Some(password) = password.as_deref() {
                            println!("Invitation password: {password}");
                        }
                        continue;
                    }
                    Some("join") => {
                        let Some(code) = words.next().filter(|value| value.len() == 8) else {
                            println!("Enter join followed by the eight-digit invitation code.");
                            continue;
                        };
                        let Ok(password) = rpassword::prompt_password("Invitation password: ")
                        else {
                            continue;
                        };
                        if password.len() != 8 {
                            continue;
                        }
                        command.code = code.into();
                        command.password = password;
                        Action::Join
                    }
                    Some("view") => {
                        if !read_request(&mut words, &mut command) {
                            continue;
                        }
                        Action::AcceptView
                    }
                    Some("control") => {
                        if !read_request(&mut words, &mut command) {
                            continue;
                        }
                        let request =
                            Uuid::parse_str(&command.request_id).expect("validated request");
                        if approval.lock().unwrap().pending != Some(request) {
                            continue;
                        }
                        let terminal_window = unsafe { GetForegroundWindow() };
                        println!(
                            "Focus the application you want to allow within four seconds. Input is restricted to that window."
                        );
                        std::thread::sleep(Duration::from_secs(4));
                        let target = InputTarget::selected(terminal_window);
                        let mut local = approval.lock().unwrap();
                        if local.pending != Some(request) {
                            continue;
                        }
                        let Some(target) = target else {
                            println!("No separate application window was selected.");
                            continue;
                        };
                        local.target = Some((request, target));
                        Action::AcceptControl
                    }
                    Some("reject") => {
                        if !read_request(&mut words, &mut command) {
                            continue;
                        }
                        Action::Decline
                    }
                    Some("end") => {
                        if let Some(value) = words.next() {
                            let Ok(id) = Uuid::parse_str(value) else {
                                continue;
                            };
                            command.request_id = id.to_string();
                        }
                        approval.lock().unwrap().target = None;
                        Action::End
                    }
                    _ => continue,
                };
                command.action = action as i32;
                if outgoing.blocking_send(command).is_err() {
                    break;
                }
            }
        });
        Some((
            Self {
                invite_password,
                stream: None,
                permission,
            },
            commands,
        ))
    }

    pub fn receive(
        &mut self,
        event: AssistanceEvent,
        binding: &InstanceBinding,
        tls: &rustls::ClientConfig,
    ) {
        match Status::try_from(event.status) {
            Ok(Status::Invitation) => {
                *self.invite_password.lock().unwrap() = Some(event.password);
                println!(
                    "Invitation code: {}. Type reveal to show the password.",
                    event.code
                );
            }
            Ok(Status::AwaitingHost) => {
                println!("Waiting for host approval. Request: {}", event.request_id)
            }
            Ok(Status::LocalApprovalNeeded) => {
                *self.invite_password.lock().unwrap() = None;
                self.permission.lock().unwrap().pending = Uuid::parse_str(&event.request_id).ok();
                println!(
                    "The requester wants assistance. Verify their identity, then type view {}, control {}, or reject {}.",
                    event.request_id, event.request_id, event.request_id
                );
            }
            Ok(Status::ViewingApproved) if !event.screen_ticket.is_empty() => {
                let Ok(ticket) = Uuid::parse_str(&event.screen_ticket) else {
                    return;
                };
                let binding = binding.clone();
                let tls = tls.clone();
                if let Some(stream) = self.stream.take() {
                    stream.abort();
                }
                let request = Uuid::parse_str(&event.request_id).ok();
                let mut local = self.permission.lock().unwrap();
                local.pending = None;
                if !event.screen_control
                    || !event.screen_sender
                    || local.target.as_ref().map(|(id, _)| *id) != request
                {
                    local.target = None;
                }
                drop(local);
                let permission = self.permission.clone();
                println!(
                    "Screen session approved. Type end {} to stop.",
                    event.request_id
                );
                self.stream = Some(tokio::spawn(async move {
                    if let Err(error) = stream(
                        binding,
                        tls,
                        ticket,
                        event.screen_sender,
                        event.screen_control,
                        permission,
                    )
                    .await
                    {
                        eprintln!("Screen stream closed: {error}");
                    }
                }));
            }
            Ok(Status::ViewingApproved) => {
                println!("This session has no available screen channel.")
            }
            Ok(Status::Closed) => {
                self.stop();
                println!("Assistance request closed.");
            }
            Ok(Status::CredentialsUnavailable) => {
                println!("Invitation credentials are unavailable.")
            }
            Ok(Status::Busy) => println!("An assistance request is already active."),
            Err(_) => {}
        }
    }

    fn stop(&mut self) {
        *self.invite_password.lock().unwrap() = None;
        *self.permission.lock().unwrap() = LocalPermission::default();
        if let Some(stream) = self.stream.take() {
            stream.abort();
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_request(
    words: &mut std::str::SplitWhitespace<'_>,
    command: &mut AssistanceCommand,
) -> bool {
    let Some(id) = words.next().and_then(|value| Uuid::parse_str(value).ok()) else {
        println!("Enter the exact request ID displayed by this client.");
        return false;
    };
    command.request_id = id.to_string();
    true
}

async fn stream(
    binding: InstanceBinding,
    tls: rustls::ClientConfig,
    ticket: Uuid,
    sender: bool,
    control: bool,
    permission: Arc<Mutex<LocalPermission>>,
) -> Result<()> {
    let mut url = binding.public_base_url.join(SCREEN_PATH)?;
    url.set_scheme("wss")
        .map_err(|_| anyhow::anyhow!("invalid screen endpoint"))?;
    let options = WebSocketConfig::default()
        .max_message_size(Some(SCREEN_FRAME_BYTES))
        .max_frame_size(Some(SCREEN_FRAME_BYTES))
        .write_buffer_size(8192)
        .max_write_buffer_size(2 * SCREEN_FRAME_BYTES);
    let (mut socket, _) = timeout(
        Duration::from_secs(8),
        tokio_tungstenite::connect_async_tls_with_config(
            url.as_str(),
            Some(options),
            false,
            Some(tokio_tungstenite::Connector::Rustls(Arc::new(tls))),
        ),
    )
    .await
    .context("screen connection timed out")?
    .map_err(|_| anyhow::anyhow!("screen connection failed"))?;
    timeout(
        Duration::from_secs(2),
        socket.send(Message::binary(ticket.as_bytes().to_vec())),
    )
    .await??;
    ensure!(
        matches!(timeout(Duration::from_secs(20), socket.next()).await?, Some(Ok(Message::Binary(bytes))) if bytes.is_empty()),
        "screen channel was not accepted"
    );
    if sender {
        let mut capture = tokio::time::interval(Duration::from_millis(140));
        capture.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                incoming = socket.next() => match incoming {
                    Some(Ok(Message::Binary(data))) if control && data.len() <= MAX_SCREEN_INPUT => {
                        let input = ScreenInput::decode(data)?;
                        if let Some((_, target)) = permission.lock().unwrap().target.as_ref() {
                            target.apply(input);
                        }
                    },
                    _ => return Ok(()),
                },
                _ = capture.tick() => {
                    let frame = tokio::task::spawn_blocking(capture_primary).await??;
                    timeout(Duration::from_secs(2), socket.send(Message::binary(frame))).await??;
                }
            }
        }
    }
    let (frames, rx) = watch::channel(None);
    let (input, mut inputs) = mpsc::channel(8);
    let mut viewer = tokio::task::spawn_blocking(move || show_viewer(rx, control.then_some(input)));
    loop {
        tokio::select! {
            result = &mut viewer => return result?,
            Some(input) = inputs.recv() => {
                timeout(Duration::from_secs(2), socket.send(Message::binary(input.encode_to_vec()))).await??;
            }
            frame = timeout(Duration::from_secs(15), socket.next()) => {
                match frame.context("screen frame timed out")? {
                    Some(Ok(Message::Binary(bytes))) if bytes.len() == SCREEN_FRAME_BYTES => {
                        frames.send_replace(Some(bytes));
                    }
                    Some(Ok(Message::Close(_))) | None => return Ok(()),
                    _ => bail!("unexpected screen stream message"),
                }
            }
        }
    }
}

fn show_viewer(
    mut frames: watch::Receiver<Option<tokio_tungstenite::tungstenite::Bytes>>,
    input: Option<mpsc::Sender<ScreenInput>>,
) -> Result<()> {
    let mut window = Window::new(
        "Matrix Remote Desktop - View only (Esc to close)",
        SCREEN_WIDTH,
        SCREEN_HEIGHT,
        WindowOptions::default(),
    )
    .map_err(|_| anyhow::anyhow!("unable to open the screen window"))?;
    window.set_target_fps(30);
    let characters = Arc::new(Mutex::new(VecDeque::new()));
    if input.is_some() {
        window.set_title("Matrix Remote Desktop - Control (Esc to close)");
        window.set_input_callback(Box::new(CharInput(characters.clone())));
    }
    let mut pixels = vec![0; SCREEN_WIDTH * SCREEN_HEIGHT];
    let mut was_active = false;
    let mut was_down = false;
    let mut last_position = None;
    let mut received_frame = false;
    while window.is_open() && !window.is_key_down(Key::Escape) {
        match frames.has_changed() {
            Ok(true) => {
                if let Some(frame) = frames.borrow_and_update().as_ref() {
                    received_frame = true;
                    for (pixel, chunk) in pixels.iter_mut().zip(frame.as_chunks::<4>().0) {
                        *pixel = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], 0]);
                    }
                }
            }
            Ok(false) => {}
            Err(_) => break,
        }
        window
            .update_with_buffer(&pixels, SCREEN_WIDTH, SCREEN_HEIGHT)
            .map_err(|_| anyhow::anyhow!("screen window presentation failed"))?;
        let active = window.is_active() && received_frame;
        let down = window.get_mouse_down(MouseButton::Left);
        if let Some(outgoing) = &input {
            let mut characters = characters.lock().unwrap();
            if active && was_active {
                for (key, character) in [(Key::Enter, '\n'), (Key::Backspace, '\u{8}')] {
                    if window.is_key_pressed(key, KeyRepeat::No) && characters.len() < 8 {
                        characters.push_back(character as u32);
                    }
                }
                let position = window
                    .get_mouse_pos(MouseMode::Discard)
                    .map(|(x, y)| (x as u32, y as u32));
                let pointer = position.and_then(|(x, y)| {
                    let kind = if down && !was_down {
                        ScreenInputKind::Click
                    } else if last_position != position {
                        ScreenInputKind::Move
                    } else {
                        return None;
                    };
                    Some(ScreenInput {
                        kind: kind as i32,
                        x,
                        y,
                        character: 0,
                    })
                });
                let event = if pointer
                    .as_ref()
                    .is_some_and(|input| input.kind == ScreenInputKind::Click as i32)
                {
                    pointer
                } else {
                    characters
                        .pop_front()
                        .map(|character| ScreenInput {
                            kind: ScreenInputKind::Character as i32,
                            x: 0,
                            y: 0,
                            character,
                        })
                        .or(pointer)
                };
                if let Some(event) = event {
                    if event.kind != ScreenInputKind::Character as i32 {
                        last_position = position;
                    }
                    outgoing
                        .try_send(event)
                        .map_err(|_| anyhow::anyhow!("remote input channel is unavailable"))?;
                }
            } else {
                characters.clear();
                last_position = None;
            }
        }
        was_active = active;
        was_down = down;
    }
    Ok(())
}

struct CharInput(Arc<Mutex<VecDeque<u32>>>);

impl InputCallback for CharInput {
    fn add_char(&mut self, character: u32) {
        if char::from_u32(character).is_some_and(|value| !value.is_control()) {
            let mut queue = self.0.lock().unwrap();
            if queue.len() < 8 {
                queue.push_back(character);
            }
        }
    }
}

struct GdiCapture {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_null() {
                SelectObject(self.memory, self.previous);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if !self.memory.is_null() {
                DeleteDC(self.memory);
            }
            if !self.screen.is_null() {
                ReleaseDC(null_mut(), self.screen);
            }
        }
    }
}

fn capture_primary() -> Result<Vec<u8>> {
    ensure!(
        interactive_desktop(),
        "the ordinary interactive desktop is no longer available"
    );
    let mut handle = GdiCapture {
        screen: unsafe { GetDC(null_mut()) },
        memory: null_mut(),
        bitmap: null_mut(),
        previous: null_mut(),
    };
    ensure!(
        !handle.screen.is_null(),
        "unable to open the primary display"
    );
    handle.memory = unsafe { CreateCompatibleDC(handle.screen) };
    ensure!(
        !handle.memory.is_null(),
        "unable to allocate a display buffer"
    );
    let bitmap_info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SCREEN_WIDTH as i32,
            biHeight: -(SCREEN_HEIGHT as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = null_mut();
    handle.bitmap = unsafe {
        CreateDIBSection(
            handle.screen,
            &bitmap_info,
            DIB_RGB_COLORS,
            &mut pixels,
            null_mut(),
            0,
        )
    };
    ensure!(
        !handle.bitmap.is_null() && !pixels.is_null(),
        "unable to allocate the display bitmap"
    );
    let previous = unsafe { SelectObject(handle.memory, handle.bitmap) };
    ensure!(
        !previous.is_null() && previous as isize != -1,
        "unable to select the display bitmap"
    );
    handle.previous = previous;
    let (width, height) = primary_size();
    ensure!(
        width > 0 && height > 0,
        "invalid primary monitor dimensions"
    );
    let (x, y, out_width, out_height) = image_rect(width, height);
    unsafe {
        pixels.cast::<u8>().write_bytes(0, SCREEN_FRAME_BYTES);
        SetStretchBltMode(handle.memory, COLORONCOLOR);
        ensure!(
            StretchBlt(
                handle.memory,
                x,
                y,
                out_width,
                out_height,
                handle.screen,
                0,
                0,
                width,
                height,
                SRCCOPY | CAPTUREBLT
            ) != 0,
            "primary monitor capture failed"
        );
        ensure!(
            GdiFlush() != 0 && interactive_desktop(),
            "display access was interrupted"
        );
        Ok(std::slice::from_raw_parts(pixels.cast::<u8>(), SCREEN_FRAME_BYTES).to_vec())
    }
}

fn primary_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

fn image_rect(width: i32, height: i32) -> (i32, i32, i32, i32) {
    let scale =
        (SCREEN_WIDTH as f64 / f64::from(width)).min(SCREEN_HEIGHT as f64 / f64::from(height));
    let out_width = ((f64::from(width) * scale).round() as i32).max(1);
    let out_height = ((f64::from(height) * scale).round() as i32).max(1);
    (
        (SCREEN_WIDTH as i32 - out_width) / 2,
        (SCREEN_HEIGHT as i32 - out_height) / 2,
        out_width,
        out_height,
    )
}

fn user_object_name(handle: HANDLE) -> Option<String> {
    let mut name = [0u16; 128];
    let mut size = 0;
    let read = unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &mut size,
        )
    };
    (read != 0).then(|| {
        String::from_utf16_lossy(
            &name[..name
                .iter()
                .position(|&value| value == 0)
                .unwrap_or(name.len())],
        )
    })
}

fn interactive_desktop() -> bool {
    unsafe {
        if user_object_name(GetProcessWindowStation()).as_deref() != Some("WinSta0")
            || user_object_name(GetThreadDesktop(GetCurrentThreadId())).as_deref()
                != Some("Default")
        {
            return false;
        }
        let input = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if input.is_null() {
            return false;
        }
        let is_default = user_object_name(input).as_deref() == Some("Default");
        CloseDesktop(input);
        is_default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an interactive Windows desktop and a temporary focused test window"]
    fn captures_and_controls_a_native_test_window() {
        assert!(
            interactive_desktop(),
            "interactive WinSta0 desktop required"
        );
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let (width, height) = primary_size();
        let prior_focus = unsafe { GetForegroundWindow() };
        let mut cursor = POINT::default();
        unsafe { GetCursorPos(&mut cursor) };
        let mut window = Window::new(
            "Matrix Remote Desktop native acceptance target",
            200,
            130,
            WindowOptions::default(),
        )
        .unwrap();
        window.set_position((width / 2 - 100) as isize, (height / 2 - 65) as isize);
        let handle = window.get_window_handle() as HWND;
        struct Restore(HWND, POINT);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    SetCursorPos(self.1.x, self.1.y);
                    SetForegroundWindow(self.0);
                }
            }
        }
        let _restore = Restore(prior_focus, cursor);
        let color = 0x0013_7caa_u32;
        let pixels = vec![color; 200 * 130];
        let characters = Arc::new(Mutex::new(VecDeque::new()));
        window.set_input_callback(Box::new(CharInput(characters.clone())));
        unsafe { SetForegroundWindow(handle) };
        for _ in 0..4 {
            window.update_with_buffer(&pixels, 200, 130).unwrap();
        }
        assert_eq!(
            unsafe { GetForegroundWindow() },
            handle,
            "test window could not take focus"
        );
        let mut center = POINT { x: 100, y: 65 };
        assert_ne!(unsafe { ClientToScreen(handle, &mut center) }, 0);
        let (left, top, image_width, image_height) = image_rect(width, height);
        let (x, y) = (
            left + center.x * image_width / width,
            top + center.y * image_height / height,
        );
        let frame = capture_primary().unwrap();
        let offset = (y as usize * SCREEN_WIDTH + x as usize) * 4;
        assert_eq!(&frame[offset..offset + 3], &color.to_le_bytes()[..3]);
        let target = InputTarget {
            window: handle as usize,
            process: window_process(handle),
            primary: (width, height),
        };
        target.apply(ScreenInput {
            kind: ScreenInputKind::Move as i32,
            x: x as u32,
            y: y as u32,
            character: 0,
        });
        let mut moved = POINT::default();
        unsafe { GetCursorPos(&mut moved) };
        assert!((moved.x - center.x).abs() < 10 && (moved.y - center.y).abs() < 10);
        target.apply(ScreenInput {
            kind: ScreenInputKind::Character as i32,
            x: 0,
            y: 0,
            character: u32::from('x'),
        });
        for _ in 0..10 {
            window.update_with_buffer(&pixels, 200, 130).unwrap();
        }
        assert!(characters.lock().unwrap().contains(&u32::from('x')));
    }
}
