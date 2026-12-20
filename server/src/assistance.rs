use std::collections::HashMap;
use std::time::Duration;

use axum::body::Bytes;
use matrix_protocol::{
    AssistanceAction as Action, AssistanceCommand, AssistanceEvent, AssistanceStatus as Status,
    ScreenInput,
};
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use uuid::Uuid;

const INVITATION_TTL: Duration = Duration::from_secs(300);
const APPROVAL_TTL: Duration = Duration::from_secs(60);
const SESSION_TTL: Duration = Duration::from_secs(7_200);
const ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const TICKET_TTL: Duration = Duration::from_secs(20);

struct Invitation {
    host: Uuid,
    password: [u8; 8],
    expires: Instant,
    failures: u8,
}

struct Pair {
    host: Uuid,
    guest: Uuid,
    expires: Instant,
    approved: bool,
    screen: Option<Screen>,
}

struct Screen {
    host_ticket: Option<Uuid>,
    guest_ticket: Option<Uuid>,
    ticket_expires: Instant,
    frames: watch::Sender<Option<Bytes>>,
    ready: watch::Sender<bool>,
    input: Option<(
        mpsc::Sender<ScreenInput>,
        Option<mpsc::Receiver<ScreenInput>>,
    )>,
}

pub(crate) struct ScreenBinding {
    pub request: Uuid,
    pub sender: bool,
    pub frames: watch::Receiver<Option<Bytes>>,
    pub ready: watch::Receiver<bool>,
    pub ticket_expires: Instant,
    pub control: bool,
    pub input: Option<mpsc::Receiver<ScreenInput>>,
}

struct Client {
    outgoing: mpsc::Sender<AssistanceEvent>,
    attempts_since: Instant,
    attempts: u8,
    screen_stream: bool,
}

#[derive(Default)]
pub(crate) struct Assistance {
    clients: HashMap<Uuid, Client>,
    invitations: HashMap<String, Invitation>,
    pairs: HashMap<Uuid, Pair>,
    global_attempts: Option<(Instant, u16)>,
}

impl Assistance {
    pub fn register(&mut self, id: Uuid, screen_stream: bool) -> mpsc::Receiver<AssistanceEvent> {
        let (outgoing, inbox) = mpsc::channel(8);
        self.clients.insert(
            id,
            Client {
                outgoing,
                attempts_since: Instant::now(),
                attempts: 0,
                screen_stream,
            },
        );
        inbox
    }

    pub fn disconnect(&mut self, id: Uuid) {
        self.clients.remove(&id);
        self.remove_invitation(id);
        if let Some(pair) = self.pair_for(id) {
            self.close_pair(pair);
        }
    }

    pub fn expire(&mut self) {
        let now = Instant::now();
        let mut expired_invitations = Vec::new();
        self.invitations.retain(|_, invite| {
            if invite.expires <= now {
                expired_invitations.push(invite.host);
                false
            } else {
                true
            }
        });
        for host in expired_invitations {
            self.notify(host, event(Status::Closed, None, Duration::ZERO));
        }
        let expired: Vec<_> = self
            .pairs
            .iter()
            .filter_map(|(id, pair)| (pair.expires <= now).then_some(*id))
            .collect();
        for id in expired {
            self.close_pair(id);
        }
    }

    pub fn handle(&mut self, id: Uuid, command: AssistanceCommand) {
        self.expire();
        let Ok(action) = Action::try_from(command.action) else {
            return;
        };
        match action {
            Action::Create => self.create(id),
            Action::Join => self.join(id, &command.code, command.password.as_bytes()),
            Action::AcceptView | Action::AcceptControl | Action::Decline | Action::End => {
                self.respond(id, action, &command.request_id);
            }
        }
    }

    fn create(&mut self, host: Uuid) {
        if self.pair_for(host).is_some() {
            self.notify(host, event(Status::Busy, None, Duration::ZERO));
            return;
        }
        self.remove_invitation(host);
        let code = loop {
            let value = u32::from_le_bytes(Uuid::new_v4().as_bytes()[..4].try_into().unwrap());
            if value < 4_200_000_000 {
                let code = format!("{:08}", value % 100_000_000);
                if !self.invitations.contains_key(&code) {
                    break code;
                }
            }
        };
        let alphabet = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let random = Uuid::new_v4();
        let password = [0, 1, 2, 3, 4, 5, 9, 10]
            .map(|index| alphabet[(random.as_bytes()[index] & 31) as usize]);
        let mut response = event(Status::Invitation, None, INVITATION_TTL);
        response.code.clone_from(&code);
        response.password = String::from_utf8(password.to_vec()).expect("ASCII credentials");
        if self.notify(host, response) {
            self.invitations.insert(
                code,
                Invitation {
                    host,
                    password,
                    failures: 0,
                    expires: Instant::now() + INVITATION_TTL,
                },
            );
        }
    }

    fn join(&mut self, guest: Uuid, code: &str, password: &[u8]) {
        let now = Instant::now();
        let Some(client) = self.clients.get_mut(&guest) else {
            return;
        };
        if now.duration_since(client.attempts_since) >= ATTEMPT_WINDOW {
            client.attempts_since = now;
            client.attempts = 0;
        }
        let global = self.global_attempts.get_or_insert((now, 0));
        if now.duration_since(global.0) >= ATTEMPT_WINDOW {
            *global = (now, 0);
        }
        if client.attempts >= 6 || global.1 >= 120 || self.pair_for(guest).is_some() {
            self.notify(
                guest,
                event(Status::CredentialsUnavailable, None, Duration::ZERO),
            );
            return;
        }
        self.clients.get_mut(&guest).unwrap().attempts += 1;
        self.global_attempts.as_mut().unwrap().1 += 1;
        let invitation = self
            .invitations
            .get_mut(code)
            .filter(|value| value.host != guest && value.failures < 5);
        let Some(invitation) = invitation else {
            self.notify(
                guest,
                event(Status::CredentialsUnavailable, None, Duration::ZERO),
            );
            return;
        };
        if !bool::from(invitation.password.as_slice().ct_eq(password)) {
            invitation.failures += 1;
            self.notify(
                guest,
                event(Status::CredentialsUnavailable, None, Duration::ZERO),
            );
            return;
        }
        let invitation = self.invitations.remove(code).unwrap();
        self.remove_invitation(guest);
        let request = Uuid::new_v4();
        let expires = (now + APPROVAL_TTL).min(invitation.expires);
        let remaining = expires - now;
        if !self.notify(guest, event(Status::AwaitingHost, Some(request), remaining)) {
            return;
        }
        if !self.notify(
            invitation.host,
            event(Status::LocalApprovalNeeded, Some(request), remaining),
        ) {
            self.notify(guest, event(Status::Closed, Some(request), Duration::ZERO));
            return;
        }
        self.pairs.insert(
            request,
            Pair {
                host: invitation.host,
                guest,
                expires,
                approved: false,
                screen: None,
            },
        );
    }

    fn respond(&mut self, id: Uuid, action: Action, request_id: &str) {
        let Ok(request) = Uuid::parse_str(request_id) else {
            if action == Action::End && request_id.is_empty() {
                self.remove_invitation(id);
                self.notify(id, event(Status::Closed, None, Duration::ZERO));
            }
            return;
        };
        let Some(pair) = self.pairs.get_mut(&request) else {
            return;
        };
        match action {
            Action::End if pair.host == id || pair.guest == id => self.close_pair(request),
            Action::Decline if pair.host == id && !pair.approved => self.close_pair(request),
            Action::AcceptView | Action::AcceptControl if pair.host == id && !pair.approved => {
                pair.approved = true;
                pair.expires = Instant::now() + SESSION_TTL;
                let (host, guest) = (pair.host, pair.guest);
                let mut host_event = event(Status::ViewingApproved, Some(request), SESSION_TTL);
                let mut guest_event = host_event.clone();
                let both_support_screen = [host, guest].iter().all(|id| {
                    self.clients
                        .get(id)
                        .is_some_and(|client| client.screen_stream)
                });
                if both_support_screen
                    && self
                        .pairs
                        .values()
                        .filter(|pair| pair.screen.is_some())
                        .count()
                        < 16
                {
                    let host_ticket = Uuid::new_v4();
                    let guest_ticket = Uuid::new_v4();
                    let control = action == Action::AcceptControl;
                    self.pairs.get_mut(&request).unwrap().screen = Some(Screen {
                        host_ticket: Some(host_ticket),
                        guest_ticket: Some(guest_ticket),
                        ticket_expires: Instant::now() + TICKET_TTL,
                        frames: watch::channel(None).0,
                        ready: watch::channel(false).0,
                        input: control.then(|| {
                            let (sender, receiver) = mpsc::channel(8);
                            (sender, Some(receiver))
                        }),
                    });
                    host_event.screen_ticket = host_ticket.to_string();
                    host_event.screen_sender = true;
                    host_event.screen_control = control;
                    guest_event.screen_ticket = guest_ticket.to_string();
                    guest_event.screen_control = control;
                }
                if !self.notify(host, host_event) || !self.notify(guest, guest_event) {
                    self.close_pair(request);
                }
            }
            _ => {}
        }
    }

    pub fn open_screen(&mut self, ticket: Uuid) -> Option<ScreenBinding> {
        let now = Instant::now();
        for (&request, pair) in &mut self.pairs {
            let Some(screen) = pair.screen.as_mut() else {
                continue;
            };
            if pair.expires <= now || screen.ticket_expires <= now {
                continue;
            }
            let sender = if screen.host_ticket == Some(ticket) {
                screen.host_ticket = None;
                true
            } else if screen.guest_ticket == Some(ticket) {
                screen.guest_ticket = None;
                false
            } else {
                continue;
            };
            if screen.host_ticket.is_none() && screen.guest_ticket.is_none() {
                screen.ready.send_replace(true);
            }
            return Some(ScreenBinding {
                request,
                sender,
                frames: screen.frames.subscribe(),
                ready: screen.ready.subscribe(),
                ticket_expires: screen.ticket_expires,
                control: screen.input.is_some(),
                input: if sender {
                    screen.input.as_mut().and_then(|(_, input)| input.take())
                } else {
                    None
                },
            });
        }
        None
    }

    pub fn publish_screen(&self, request: Uuid, frame: Bytes) -> bool {
        let Some(pair) = self.pairs.get(&request) else {
            return false;
        };
        if pair.expires <= Instant::now() {
            return false;
        }
        let Some(screen) = &pair.screen else {
            return false;
        };
        screen.frames.send_replace(Some(frame));
        true
    }

    pub fn screen_disconnected(&mut self, request: Uuid) {
        self.close_pair(request);
    }

    pub fn forward_input(&self, request: Uuid, input: ScreenInput) -> bool {
        self.pairs
            .get(&request)
            .filter(|pair| pair.expires > Instant::now())
            .and_then(|pair| pair.screen.as_ref())
            .and_then(|screen| screen.input.as_ref())
            .is_some_and(|(sender, _)| sender.try_send(input).is_ok())
    }

    fn notify(&self, id: Uuid, event: AssistanceEvent) -> bool {
        self.clients
            .get(&id)
            .is_some_and(|client| client.outgoing.try_send(event).is_ok())
    }

    fn remove_invitation(&mut self, host: Uuid) {
        self.invitations
            .retain(|_, invitation| invitation.host != host);
    }

    fn pair_for(&self, id: Uuid) -> Option<Uuid> {
        self.pairs
            .iter()
            .find_map(|(request, pair)| (pair.host == id || pair.guest == id).then_some(*request))
    }

    fn close_pair(&mut self, request: Uuid) {
        if let Some(pair) = self.pairs.remove(&request) {
            for id in [pair.host, pair.guest] {
                self.notify(id, event(Status::Closed, Some(request), Duration::ZERO));
            }
        }
    }
}

fn event(status: Status, request: Option<Uuid>, duration: Duration) -> AssistanceEvent {
    AssistanceEvent {
        status: status as i32,
        code: String::new(),
        password: String::new(),
        request_id: request.map_or_else(String::new, |id| id.to_string()),
        seconds_remaining: duration.as_secs() as u32,
        screen_ticket: String::new(),
        screen_sender: false,
        screen_control: false,
    }
}
