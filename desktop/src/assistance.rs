use std::io::{BufRead, BufReader, Read, Stdin};

use anyhow::{Result, ensure};
use matrix_protocol::{AssistanceCommand, AssistanceEvent, MAX_ASSISTANCE_MESSAGE};
use tokio::sync::mpsc;

pub fn read_line(input: &mut impl BufRead, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input
        .take((limit + 2) as u64)
        .read_until(b'\n', &mut bytes)?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    ensure!(bytes.len() <= limit, "desktop command is too large");
    Ok(bytes)
}

pub fn commands(mut input: BufReader<Stdin>) -> mpsc::Receiver<AssistanceCommand> {
    let (outgoing, commands) = mpsc::channel(8);
    std::thread::spawn(move || {
        while let Ok(line) = read_line(&mut input, MAX_ASSISTANCE_MESSAGE) {
            if line.is_empty() {
                break;
            }
            let Ok(command) = serde_json::from_slice(&line) else {
                continue;
            };
            if outgoing.blocking_send(command).is_err() {
                break;
            }
        }
    });
    commands
}

pub fn publish(event: AssistanceEvent) -> Result<()> {
    println!("MATRIX_ASSISTANCE {}", serde_json::to_string(&event)?);
    Ok(())
}
