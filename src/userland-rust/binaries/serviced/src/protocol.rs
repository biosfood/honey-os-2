#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Command {
    Start {
        name: String,
        restart: u32,
        argv: Vec<String>,
    },
    Stop {
        name: String,
    },
}

pub fn extract_next_command(buf: &mut Vec<u8>) -> Option<Command> {
    // 1. Skip leading delimiters (newlines, nulls, carriage returns, spaces)
    let first_valid = buf
        .iter()
        .position(|&b| b != 0 && b != b'\n' && b != b'\r' && b != b' ');
    match first_valid {
        Some(0) => {}
        Some(pos) => {
            buf.drain(..pos);
        }
        None => {
            buf.clear();
            return None;
        }
    }

    // 2. We want to find the boundary of a command.
    // In our protocol, a command consists of tokens separated by '\0' or '\n'.
    // The command is terminated by either:
    // - Two delimiters in a row (e.g. \0\0 or \n\n)
    // - Or an empty token after the command payload
    // Let's find tokens by scanning for delimiters.
    let mut tokens: Vec<String> = Vec::new();
    let mut token_start = 0;
    let mut i = 0;
    let mut command_end_idx = None;

    while i < buf.len() {
        let b = buf[i];
        if b == 0 || b == b'\n' {
            let token_bytes = &buf[token_start..i];
            let token_str = std::str::from_utf8(token_bytes).unwrap_or("").trim();
            if token_str.is_empty() {
                // An empty token after we already have some tokens means end of command!
                if !tokens.is_empty() {
                    command_end_idx = Some(i + 1);
                    break;
                }
                // Otherwise it's just extra empty space between commands
                token_start = i + 1;
            } else {
                tokens.push(token_str.to_string());
                token_start = i + 1;
            }
        }
        i += 1;
    }

    let end_idx = command_end_idx?;
    buf.drain(..end_idx);

    if tokens.is_empty() {
        return None;
    }

    parse_tokens(&tokens)
}

fn parse_tokens(tokens: &[String]) -> Option<Command> {
    let verb = tokens[0].to_uppercase();
    match verb.as_str() {
        "START" => {
            if tokens.len() < 2 {
                return None;
            }
            let name = tokens[1].clone();
            let mut restart = 0;
            let mut command_idx = None;

            for (idx, tok) in tokens.iter().enumerate().skip(2) {
                if tok.eq_ignore_ascii_case("COMMAND") {
                    command_idx = Some(idx);
                    break;
                }
                let upper = tok.to_uppercase();
                if let Some(val) = upper.strip_prefix("RESTART=") {
                    if let Ok(n) = val.parse::<u32>() {
                        restart = n;
                    }
                }
            }

            let cmd_start = command_idx?;
            let argv = tokens[cmd_start + 1..].to_vec();
            if argv.is_empty() {
                return None;
            }

            Some(Command::Start {
                name,
                restart,
                argv,
            })
        }
        "STOP" => {
            if tokens.len() < 2 {
                return None;
            }
            Some(Command::Stop {
                name: tokens[1].clone(),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_null_delimited_start() {
        let mut buf = b"START\0init-serial\0RESTART=5\0COMMAND\0/bin/serial\00\0\0".to_vec();
        let cmd = extract_next_command(&mut buf).unwrap();
        assert_eq!(
            cmd,
            Command::Start {
                name: "init-serial".to_string(),
                restart: 5,
                argv: vec!["/bin/serial".to_string(), "0".to_string()]
            }
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn test_extract_newline_delimited_start() {
        let mut buf = b"START\npty\nWAIT_READY=1\nCOMMAND\n/bin/pty\n\n".to_vec();
        let cmd = extract_next_command(&mut buf).unwrap();
        assert_eq!(
            cmd,
            Command::Start {
                name: "pty".to_string(),
                restart: 0,
                argv: vec!["/bin/pty".to_string()]
            }
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn test_extract_stop_command() {
        let mut buf = b"STOP\0dev-usb-0\0\0".to_vec();
        let cmd = extract_next_command(&mut buf).unwrap();
        assert_eq!(
            cmd,
            Command::Stop {
                name: "dev-usb-0".to_string()
            }
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn test_multiple_commands() {
        let mut buf = b"START\na\nCOMMAND\n/bin/a\n\nSTART\nb\nCOMMAND\n/bin/b\n\n".to_vec();
        let cmd1 = extract_next_command(&mut buf).unwrap();
        assert_eq!(
            cmd1,
            Command::Start {
                name: "a".to_string(),
                restart: 0,
                argv: vec!["/bin/a".to_string()]
            }
        );
        let cmd2 = extract_next_command(&mut buf).unwrap();
        assert_eq!(
            cmd2,
            Command::Start {
                name: "b".to_string(),
                restart: 0,
                argv: vec!["/bin/b".to_string()]
            }
        );
        assert!(buf.is_empty());
    }
}
