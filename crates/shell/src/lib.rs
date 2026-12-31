#![no_std]

use core::fmt::{self, Write};
use phoenix_syscall_abi::{
    INPUT_EVENT_DEVICE, INPUT_EVENT_KEY, INPUT_EVENT_MOUSE, InputEventRecord, NetworkConsoleStatus,
    NetworkLinkState,
};

pub const MAX_ARGUMENTS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    TooManyArguments,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Command<'a> {
    pub name: &'a str,
    arguments: [&'a str; MAX_ARGUMENTS],
    argument_count: usize,
}

impl<'a> Command<'a> {
    pub const fn argument_count(&self) -> usize {
        self.argument_count
    }

    pub fn argument(&self, index: usize) -> Option<&'a str> {
        (index < self.argument_count).then_some(self.arguments[index])
    }
}

pub trait ShellIo {
    fn write(&mut self, bytes: &[u8]) -> Result<(), ()>;
    fn cat(&mut self, path: &str) -> Result<(), ()>;
    fn read_input(&mut self) -> Result<InputEventRecord, ()>;
    fn network_status(&mut self) -> Result<NetworkConsoleStatus, ()>;
    fn network_set_loopback(&mut self, enabled: bool) -> Result<(), ()>;
}

pub fn parse(line: &str) -> Result<Command<'_>, ParseError> {
    let mut parts = line.split_ascii_whitespace();
    let Some(name) = parts.next() else {
        return Err(ParseError::Empty);
    };

    let mut arguments = [""; MAX_ARGUMENTS];
    let mut argument_count = 0;
    for part in parts {
        if argument_count == MAX_ARGUMENTS {
            return Err(ParseError::TooManyArguments);
        }
        arguments[argument_count] = part;
        argument_count += 1;
    }

    Ok(Command {
        name,
        arguments,
        argument_count,
    })
}

pub fn execute<I: ShellIo>(command: Command<'_>, io: &mut I) -> i32 {
    match command.name {
        "help" => write_help(io),
        "echo" => echo(command, io),
        "cat" => cat(command, io),
        "input" => read_input(command, io),
        "net" => network(command, io),
        "true" => 0,
        "false" => 1,
        _ => {
            let _ = io.write(b"phxsh: unknown command: ");
            let _ = io.write(command.name.as_bytes());
            let _ = io.write(b"\n");
            127
        }
    }
}

fn write_help<I: ShellIo>(io: &mut I) -> i32 {
    let text = b"PhoenixOS shell\ncommands: help echo cat input net true false\n";
    if io.write(text).is_ok() { 0 } else { 1 }
}

fn echo<I: ShellIo>(command: Command<'_>, io: &mut I) -> i32 {
    for index in 0..command.argument_count {
        if index != 0 && io.write(b" ").is_err() {
            return 1;
        }
        let Some(argument) = command.argument(index) else {
            return 1;
        };
        if io.write(argument.as_bytes()).is_err() {
            return 1;
        }
    }
    if io.write(b"\n").is_err() { 1 } else { 0 }
}

fn cat<I: ShellIo>(command: Command<'_>, io: &mut I) -> i32 {
    if command.argument_count != 1 {
        let _ = io.write(b"usage: cat <path>\n");
        return 2;
    }
    let Some(path) = command.argument(0) else {
        return 2;
    };
    if io.cat(path).is_ok() { 0 } else { 1 }
}

struct ShellWriter<'a, I: ShellIo>(&'a mut I);

impl<I: ShellIo> Write for ShellWriter<'_, I> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.write(text.as_bytes()).map_err(|_| fmt::Error)
    }
}

/// Local shell controls only the existing software loopback route; actual
/// authorization and state checks remain in the kernel.
fn network<I: ShellIo>(command: Command<'_>, io: &mut I) -> i32 {
    match (
        command.argument_count(),
        command.argument(0),
        command.argument(1),
    ) {
        (1, Some("status"), None) => {
            let Ok(status) = io.network_status() else {
                let _ = io.write(b"net: unavailable or no permission\n");
                return 1;
            };
            let l = status.local_ipv4;
            let p = status.peer_ipv4;
            let link = match status.link {
                NetworkLinkState::Unknown => "unknown",
                NetworkLinkState::Down => "down",
                NetworkLinkState::Up => "up",
            };
            let mut writer = ShellWriter(io);
            if writeln!(
                writer,
                "net status loopback={} local={}.{}.{}.{} peer={}.{}.{}.{} link={}",
                if status.loopback_enabled { "on" } else { "off" },
                l[0],
                l[1],
                l[2],
                l[3],
                p[0],
                p[1],
                p[2],
                p[3],
                link
            )
            .is_ok()
            {
                0
            } else {
                1
            }
        }
        (2, Some("loopback"), Some(value @ ("on" | "off"))) => {
            if io.network_set_loopback(value == "on").is_err() {
                let _ = io.write(b"net: busy, unavailable or no permission\n");
                return 1;
            }
            let mut writer = ShellWriter(io);
            if writeln!(writer, "net loopback={value}").is_ok() {
                0
            } else {
                1
            }
        }
        _ => {
            let _ = io.write(b"usage: net status | net loopback on|off\n");
            2
        }
    }
}

/// Показывает одну запись системы ввода без выделения динамической памяти.
/// Возвращает ошибку, если очередь пуста или процессу не выдано право.
fn read_input<I: ShellIo>(command: Command<'_>, io: &mut I) -> i32 {
    if command.argument_count != 0 {
        let _ = io.write(b"usage: input\n");
        return 2;
    }
    let event = match io.read_input() {
        Ok(event) => event,
        Err(()) => {
            let _ = io.write(b"input: no event or no permission\n");
            return 1;
        }
    };
    let mut writer = ShellWriter(io);
    let output = match event.kind {
        INPUT_EVENT_KEY => writeln!(
            writer,
            "input key source={} usage={} pressed={} modifiers={} seq={} lost={}",
            event.source, event.code, event.value, event.flags, event.sequence, event.lost
        ),
        INPUT_EVENT_MOUSE => writeln!(
            writer,
            "input mouse source={} buttons={} dx={} dy={} wheel={} seq={} lost={}",
            event.source, event.flags, event.x, event.y, event.wheel, event.sequence, event.lost
        ),
        INPUT_EVENT_DEVICE => writeln!(
            writer,
            "input device source={} connected={} seq={} lost={}",
            event.source,
            u32::from(event.code == phoenix_syscall_abi::INPUT_DEVICE_CONNECTED),
            event.sequence,
            event.lost
        ),
        _ => Err(fmt::Error),
    };
    if output.is_ok() { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestIo {
        output: [u8; 128],
        length: usize,
        cat_path: [u8; 32],
        cat_length: usize,
        input_event: Option<InputEventRecord>,
        net_status: Option<NetworkConsoleStatus>,
        net_updates: usize,
        net_denied: bool,
    }

    impl TestIo {
        const fn new() -> Self {
            Self {
                output: [0; 128],
                length: 0,
                cat_path: [0; 32],
                cat_length: 0,
                input_event: None,
                net_status: None,
                net_updates: 0,
                net_denied: false,
            }
        }

        fn output(&self) -> &[u8] {
            &self.output[..self.length]
        }
    }

    impl ShellIo for TestIo {
        fn write(&mut self, bytes: &[u8]) -> Result<(), ()> {
            let end = self.length.checked_add(bytes.len()).ok_or(())?;
            if end > self.output.len() {
                return Err(());
            }
            self.output[self.length..end].copy_from_slice(bytes);
            self.length = end;
            Ok(())
        }

        fn cat(&mut self, path: &str) -> Result<(), ()> {
            if path.len() > self.cat_path.len() {
                return Err(());
            }
            self.cat_path[..path.len()].copy_from_slice(path.as_bytes());
            self.cat_length = path.len();
            self.write(b"file-data")
        }

        fn read_input(&mut self) -> Result<InputEventRecord, ()> {
            self.input_event.take().ok_or(())
        }
        fn network_status(&mut self) -> Result<NetworkConsoleStatus, ()> {
            self.net_status.ok_or(())
        }
        fn network_set_loopback(&mut self, enabled: bool) -> Result<(), ()> {
            self.net_updates += 1;
            if self.net_denied {
                return Err(());
            }
            let status = self.net_status.as_mut().ok_or(())?;
            status.loopback_enabled = enabled;
            Ok(())
        }
    }

    #[test]
    fn parses_command_without_heap() {
        let command = parse("echo one two").unwrap();
        assert_eq!(command.name, "echo");
        assert_eq!(command.argument_count(), 2);
        assert_eq!(command.argument(0), Some("one"));
        assert_eq!(command.argument(1), Some("two"));
    }

    #[test]
    fn rejects_excessive_argument_count() {
        assert_eq!(
            parse("echo 1 2 3 4 5 6 7 8 9"),
            Err(ParseError::TooManyArguments)
        );
    }

    #[test]
    fn echo_writes_arguments_and_newline() {
        let mut io = TestIo::new();
        assert_eq!(execute(parse("echo Phoenix OS").unwrap(), &mut io), 0);
        assert_eq!(io.output(), b"Phoenix OS\n");
    }

    #[test]
    fn cat_uses_file_adapter() {
        let mut io = TestIo::new();
        assert_eq!(execute(parse("cat /hello.txt").unwrap(), &mut io), 0);
        assert_eq!(&io.cat_path[..io.cat_length], b"/hello.txt");
        assert_eq!(io.output(), b"file-data");
    }

    #[test]
    fn unknown_command_returns_shell_status_127() {
        let mut io = TestIo::new();
        assert_eq!(execute(parse("missing").unwrap(), &mut io), 127);
        assert_eq!(io.output(), b"phxsh: unknown command: missing\n");
    }
    #[test]
    fn input_command_displays_queued_keyboard_event() {
        let mut io = TestIo::new();
        let mut event = InputEventRecord::key(1, 4, true, 0);
        event.sequence = 5;
        io.input_event = Some(event);
        assert_eq!(execute(parse("input").unwrap(), &mut io), 0);
        assert_eq!(
            io.output(),
            b"input key source=1 usage=4 pressed=1 modifiers=0 seq=5 lost=0\n"
        );
    }

    #[test]
    fn input_command_requires_no_arguments_and_a_readable_event() {
        let mut io = TestIo::new();
        assert_eq!(execute(parse("input extra").unwrap(), &mut io), 2);
        let mut io = TestIo::new();
        assert_eq!(execute(parse("input").unwrap(), &mut io), 1);
        assert_eq!(io.output(), b"input: no event or no permission\n");
    }

    #[test]
    fn input_command_displays_signed_mouse_delta_and_loss_count() {
        let mut io = TestIo::new();
        let mut event = InputEventRecord::mouse(2, 1, 12, -6, 0);
        event.sequence = 8;
        event.lost = 2;
        io.input_event = Some(event);
        assert_eq!(execute(parse("input").unwrap(), &mut io), 0);
        assert_eq!(
            io.output(),
            b"input mouse source=2 buttons=1 dx=12 dy=-6 wheel=0 seq=8 lost=2\n"
        );
    }
    #[test]
    fn network_console_exact_status_and_configuration() {
        let mut io = TestIo::new();
        io.net_status = Some(NetworkConsoleStatus {
            loopback_enabled: true,
            link: NetworkLinkState::Unknown,
            local_ipv4: [192, 0, 2, 1],
            peer_ipv4: [192, 0, 2, 2],
        });
        assert_eq!(execute(parse("net status").unwrap(), &mut io), 0);
        assert_eq!(
            io.output(),
            b"net status loopback=on local=192.0.2.1 peer=192.0.2.2 link=unknown\n"
        );
        io.length = 0;
        assert_eq!(execute(parse("net loopback off").unwrap(), &mut io), 0);
        assert_eq!(io.output(), b"net loopback=off\n");
        assert_eq!(io.net_updates, 1);
        assert!(!io.net_status.unwrap().loopback_enabled);
        io.length = 0;
        assert_eq!(execute(parse("net loopback on").unwrap(), &mut io), 0);
        assert!(io.net_status.unwrap().loopback_enabled);
    }
    #[test]
    fn network_console_bad_inputs_do_not_call_configuration() {
        let mut io = TestIo::new();
        for cmd in [
            "net",
            "net status extra",
            "net loopback",
            "net loopback maybe",
            "net loopback on extra",
            "net ip 1.2.3.4",
            "net ping 192.0.2.2",
            "net remote",
        ] {
            io.length = 0;
            assert_eq!(execute(parse(cmd).unwrap(), &mut io), 2);
            assert_eq!(io.output(), b"usage: net status | net loopback on|off\n");
        }
        assert_eq!(io.net_updates, 0);
    }
    #[test]
    fn network_console_denial_no_false_success() {
        let mut io = TestIo::new();
        assert_eq!(execute(parse("net status").unwrap(), &mut io), 1);
        assert_eq!(io.output(), b"net: unavailable or no permission\n");
        io.length = 0;
        io.net_status = Some(NetworkConsoleStatus {
            loopback_enabled: true,
            link: NetworkLinkState::Down,
            local_ipv4: [192, 0, 2, 1],
            peer_ipv4: [192, 0, 2, 2],
        });
        io.net_denied = true;
        assert_eq!(execute(parse("net loopback off").unwrap(), &mut io), 1);
        assert_eq!(io.output(), b"net: busy, unavailable or no permission\n");
        assert!(io.net_status.unwrap().loopback_enabled);
    }
}
