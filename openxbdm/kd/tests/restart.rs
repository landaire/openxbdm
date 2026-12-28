//! One `host` command and consoles that start again: at the same and at
//! another address, announced and not, on a network that loses, doubles and
//! delays datagrams. The kernels are simulated.

mod simulation;

use std::collections::BTreeSet;
use std::fmt::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use openxbdm_kd::FileOpenAnswer;
use openxbdm_kd::KdClient;
use openxbdm_kd::KdError;
use openxbdm_kd::Notification;
use openxbdm_kd::client::Direction;
use openxbdm_kd::commands;
use openxbdm_kd::hardware_address::HardwareAddress;
use openxbdm_kd::host_files::FileMapping;

use self::simulation::Boot;
use self::simulation::Console;
use self::simulation::Faults;
use self::simulation::Outcome;
use self::simulation::SimulatedTransport;
use self::simulation::Step;
use self::simulation::World;

const APIPA: &str = "169.254.94.110:50000";
const OTHER_APIPA: &str = "169.254.25.85:50000";
const DHCP: &str = "192.168.1.24:50000";
const KERNEL: &str = r"host:\xboxromw2d.bin";
const XAM: &str = r"host:\Device\Harddisk0\Partition1\DEVKIT\FlashEx\xam.xex";
const NOT_MAPPED: &str = r"host:\Device\Flash\bootanim.xex";

const CONSOLE: HardwareAddress = HardwareAddress([2, 0, 0, 0, 0, 1]);
const OTHER_CONSOLE: HardwareAddress = HardwareAddress([2, 0, 0, 0, 0, 2]);

/// From the end of a kernel to the network setup of the next one.
const SHADOW_BOOT: Duration = Duration::from_secs(3);
const COLD_BOOT: Duration = Duration::from_secs(12);

fn seconds(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

fn boot(address: &str, delay: Duration, steps: impl IntoIterator<Item = Step>) -> Boot {
    Boot {
        address: address.parse().unwrap(),
        delay,
        steps: steps.into_iter().collect(),
    }
}

/// The kernel of the flash, which starts the second stage.
fn first_stage(address: &str, delay: Duration) -> Boot {
    boot(
        address,
        delay,
        [
            Step::Print("0x72 INIT_BOOT_ANIMATION\n"),
            Step::Fetch(NOT_MAPPED),
            Step::Load("bootanim.xex"),
            Step::Run(seconds(4)),
            Step::Fetch(KERNEL),
            Step::End,
        ],
    )
}

fn second_stage(address: &str, end: impl IntoIterator<Item = Step>) -> Boot {
    let steps = [
        Step::Print("AUDIODRV: "),
        Step::Print("Initialization Complete\n"),
        Step::Run(seconds(7)),
        Step::Fetch(XAM),
        Step::Load("xam.xex"),
        Step::Run(seconds(10)),
    ];

    boot(address, SHADOW_BOOT, steps.into_iter().chain(end))
}

/// The end of a kernel that crashes and writes a dump. The console starts
/// again without an announcement.
fn crash() -> [Step; 6] {
    [
        Step::Fault,
        Step::Print("Dump: Collecting header data...\n"),
        Step::Busy(seconds(60)),
        Step::Print("Writing header\n"),
        Step::Busy(seconds(1)),
        Step::Reset,
    ]
}

struct Run {
    world: Arc<Mutex<World>>,
    notifications: Arc<Mutex<String>>,
}

impl Run {
    /// Runs the `host` command until the consoles are done.
    fn new(consoles: Vec<Console>, faults: Faults) -> Self {
        Self::started_at(Duration::ZERO, consoles, faults)
    }

    fn started_at(started: Duration, consoles: Vec<Console>, faults: Faults) -> Self {
        Self::with_transport(consoles, faults, started, KdClient::follow_target)
    }

    fn with_fixed_target(consoles: Vec<Console>) -> Self {
        Self::with_transport(consoles, Faults::default(), Duration::ZERO, |_| {})
    }

    fn with_transport(
        consoles: Vec<Console>,
        faults: Faults,
        started: Duration,
        configure: fn(&mut KdClient<SimulatedTransport>),
    ) -> Self {
        let world = Arc::new(Mutex::new(World::new(consoles, faults)));
        let mut client = KdClient::new(SimulatedTransport::discover(Arc::clone(&world), started));
        configure(&mut client);

        let notifications = Arc::new(Mutex::new(String::new()));
        let notified = Arc::clone(&notifications);
        client.set_notify(Box::new(move |notification| {
            write_notification(&mut notified.lock().unwrap(), &notification);
        }));

        let files = [KERNEL, XAM].map(|path| FileMapping {
            console_path: path.to_owned(),
            local_path: fixture_path("served.txt"),
        });
        let error = commands::host(&mut client, files.to_vec(), Vec::new(), None).unwrap_err();
        assert!(
            format!("{error:?}").contains("end of the simulation"),
            "{error:?}"
        );

        Self {
            world,
            notifications,
        }
    }

    fn outcomes(&self, console: usize) -> Vec<(usize, Outcome)> {
        self.world.lock().unwrap().consoles[console]
            .outcomes
            .clone()
    }

    fn datagrams(&self) -> usize {
        self.world.lock().unwrap().datagrams
    }

    fn sent_to(&self, address: &str) -> usize {
        let address: SocketAddr = address.parse().unwrap();

        self.world
            .lock()
            .unwrap()
            .exchanged
            .iter()
            .filter(|exchanged| exchanged.direction == Direction::Sent && exchanged.peer == address)
            .count()
    }

    fn warnings(&self) -> Vec<String> {
        self.notifications
            .lock()
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("KernelMissing") || line.starts_with("StartUnheard"))
            .map(str::to_owned)
            .collect()
    }

    fn transcript(&self) -> String {
        format!(
            "{}\n{}",
            self.notifications.lock().unwrap(),
            self.world.lock().unwrap().transcript()
        )
    }
}

fn fixture_path(name: &str) -> PathBuf {
    // Buck2 sets CARGO_MANIFEST_DIR at run time relative to the project root,
    // where its tests run; the compile-time value does not serve.
    let manifest_dir =
        std::env::var_os("CARGO_MANIFEST_DIR").expect("the test runner sets CARGO_MANIFEST_DIR");

    PathBuf::from(manifest_dir)
        .join("tests/fixtures")
        .join(name)
}

/// Without the local path, which depends on the test runner.
fn write_notification(out: &mut String, notification: &Notification<'_>) {
    match notification {
        Notification::Print(text) => {
            writeln!(out, "print {:?}", String::from_utf8_lossy(text)).unwrap();
        }
        Notification::FileOpen { path, answer } => {
            let answer = match answer {
                FileOpenAnswer::Served { .. } => "served",
                FileOpenAnswer::NotMapped => "not mapped",
                FileOpenAnswer::Failed { .. } => "failed",
            };
            writeln!(out, "file open {path}: {answer}").unwrap();
        }
        Notification::FileClosed {
            console_path,
            bytes_served,
        } => writeln!(out, "file close {console_path}: {bytes_served} bytes").unwrap(),
        Notification::LoadSymbols { path, unload, .. } => writeln!(
            out,
            "{} {}",
            if *unload { "unload" } else { "load" },
            String::from_utf8_lossy(path)
        )
        .unwrap(),
        Notification::Beacon(_) => {}
        other => writeln!(out, "{other:?}").unwrap(),
    }
}

fn served(boot: usize, path: &'static str) -> (usize, Outcome) {
    let bytes = std::fs::read(fixture_path("served.txt")).unwrap();

    (boot, Outcome::Served { path, bytes })
}

fn not_mapped(boot: usize) -> (usize, Outcome) {
    (boot, Outcome::NotServed { path: NOT_MAPPED })
}

/// Two starts with two stages each and a crash between them. Each kernel has
/// another address than the one before it.
fn crashing_console() -> Console {
    Console::new(
        CONSOLE,
        [
            first_stage(APIPA, Duration::ZERO),
            second_stage(DHCP, crash()),
            first_stage(OTHER_APIPA, COLD_BOOT),
            second_stage(APIPA, []),
        ],
    )
}

fn outcomes_of_crashing_console() -> Vec<(usize, Outcome)> {
    vec![
        not_mapped(0),
        served(0, KERNEL),
        served(1, XAM),
        (1, Outcome::Continued),
        not_mapped(2),
        served(2, KERNEL),
        served(3, XAM),
    ]
}

/// Two starts with two stages each at one address.
fn console_at_one_address() -> Console {
    Console::new(
        CONSOLE,
        [
            first_stage(DHCP, Duration::ZERO),
            second_stage(DHCP, [Step::End]),
            first_stage(DHCP, COLD_BOOT),
            second_stage(DHCP, []),
        ],
    )
}

fn outcomes_of_console_at_one_address() -> Vec<(usize, Outcome)> {
    vec![
        not_mapped(0),
        served(0, KERNEL),
        served(1, XAM),
        not_mapped(2),
        served(2, KERNEL),
        served(3, XAM),
    ]
}

/// The next kernel starts before the silence of the reset one shows its end.
fn quick_console() -> Console {
    let steps = [Step::Fetch(KERNEL), Step::Run(seconds(10)), Step::Reset];

    Console::new(
        CONSOLE,
        [
            boot(DHCP, Duration::ZERO, steps),
            first_stage(APIPA, Duration::ZERO),
        ],
    )
}

fn outcomes_of_quick_console() -> Vec<(usize, Outcome)> {
    vec![served(0, KERNEL), not_mapped(1), served(1, KERNEL)]
}

/// A kernel that ran before the host starts. Its next kernels are heard from
/// their first packet on.
fn running_console() -> Console {
    let steps = [
        Step::Run(seconds(60)),
        Step::Fetch(NOT_MAPPED),
        Step::Print("Neon: loaded\n"),
        Step::Load("dash.xex"),
        Step::Fetch(XAM),
        Step::Run(seconds(4)),
    ];

    Console::new(
        CONSOLE,
        [
            boot(DHCP, Duration::ZERO, steps.into_iter().chain(crash())),
            first_stage(DHCP, COLD_BOOT),
            second_stage(APIPA, []),
        ],
    )
}

fn outcomes_of_running_console() -> Vec<(usize, Outcome)> {
    vec![
        not_mapped(0),
        served(0, XAM),
        (0, Outcome::Continued),
        not_mapped(1),
        served(1, KERNEL),
        served(2, XAM),
    ]
}

#[test]
fn second_stage_at_another_address() {
    let console = Console::new(
        CONSOLE,
        [first_stage(APIPA, Duration::ZERO), second_stage(DHCP, [])],
    );
    let run = Run::new(vec![console], Faults::default());

    insta::assert_snapshot!(run.transcript());
}

#[test]
fn every_start_is_served() {
    let run = Run::new(vec![crashing_console()], Faults::default());
    assert_eq!(run.outcomes(0), outcomes_of_crashing_console());

    let run = Run::new(vec![console_at_one_address()], Faults::default());
    assert_eq!(run.outcomes(0), outcomes_of_console_at_one_address());
}

/// A console, the time at which the host starts, and what its kernels get.
struct Case {
    console: fn() -> Console,
    started: Duration,
    expected: Vec<(usize, Outcome)>,
}

impl Case {
    fn all() -> [Self; 4] {
        [
            Self {
                console: crashing_console,
                started: Duration::ZERO,
                expected: outcomes_of_crashing_console(),
            },
            Self {
                console: console_at_one_address,
                started: Duration::ZERO,
                expected: outcomes_of_console_at_one_address(),
            },
            Self {
                console: quick_console,
                started: Duration::ZERO,
                expected: outcomes_of_quick_console(),
            },
            Self {
                console: running_console,
                started: seconds(40),
                expected: outcomes_of_running_console(),
            },
        ]
    }

    fn run(&self, faults: Faults) -> Run {
        Run::started_at(self.started, vec![(self.console)()], faults)
    }
}

/// Runs every case with the faults that `make` returns for the index of each
/// datagram.
fn sweep(make: impl Fn(usize) -> Faults) {
    for case in Case::all() {
        let datagrams = case.run(Faults::default()).datagrams();

        for index in 0..datagrams {
            let run = case.run(make(index));
            assert!(
                run.outcomes(0) == case.expected,
                "datagram {index} of {datagrams}\n{}",
                run.transcript()
            );
        }
    }
}

#[test]
fn lost_datagrams_are_repeated() {
    sweep(|index| Faults {
        lost: vec![index],
        ..Faults::default()
    });
    sweep(|index| Faults {
        lost: vec![index, index + 1, index + 2],
        ..Faults::default()
    });
}

#[test]
fn copies_do_not_disturb() {
    for delay in [0, 1, 700] {
        sweep(|index| Faults {
            doubled: vec![(index, Duration::from_millis(delay))],
            ..Faults::default()
        });
    }
}

/// Packets that arrive when the next kernel runs.
#[test]
fn packets_of_an_earlier_kernel_do_not_disturb() {
    for delay in [9, 25] {
        sweep(|index| Faults {
            doubled: vec![(index, seconds(delay))],
            ..Faults::default()
        });
    }
}

/// Asserts that every kernel got its files except the one in which a fault
/// occurred.
fn assert_others_served(run: &Run, expected: &[(usize, Outcome)], fault: usize) {
    let of_boot = |outcomes: &[(usize, Outcome)], boot: usize| -> Vec<Outcome> {
        outcomes
            .iter()
            .filter(|(of, _)| *of == boot)
            .map(|(_, outcome)| outcome.clone())
            .collect()
    };
    let outcomes = run.outcomes(0);
    let differing = (0..4)
        .filter(|&boot| of_boot(&outcomes, boot) != of_boot(expected, boot))
        .count();

    assert!(
        differing <= 1,
        "datagram {fault}\n{outcomes:?}\n{}",
        run.transcript()
    );
}

/// The kernel ends without an announcement at each of its datagrams.
#[test]
fn next_kernel_is_served_after_a_reset_in_any_state() {
    for case in Case::all() {
        let heard = case.run(Faults::default()).world.lock().unwrap().consoles[0].heard();

        for index in heard {
            let run = case.run(Faults {
                cut: Some(index),
                ..Faults::default()
            });
            assert_others_served(&run, &case.expected, index);
        }
    }
}

/// The network fails for longer than the kernel repeats a message. The kernel
/// gives up the debugger and comes back.
#[test]
fn next_kernel_is_served_after_an_outage_in_any_state() {
    for case in Case::all() {
        let datagrams = case.run(Faults::default()).datagrams();

        for index in 0..datagrams {
            let run = case.run(Faults {
                outage: Some((index, Duration::from_millis(2500))),
                ..Faults::default()
            });
            assert_others_served(&run, &case.expected, index);
        }
    }
}

/// The network is away for longer than the host repeats a packet. A kernel
/// that waits for the host gets its answer when the network comes back.
#[test]
fn waiting_kernel_is_served_after_a_long_outage() {
    for case in Case::all() {
        let datagrams = case.run(Faults::default()).datagrams();

        // The first datagram discovers the target.
        for (index, length) in
            (1..datagrams).flat_map(|index| [13, 30, 120].map(|length| (index, seconds(length))))
        {
            let run = case.run(Faults {
                outage: Some((index, length)),
                ..Faults::default()
            });
            let outcomes = run.outcomes(0);
            let world = run.world.lock().unwrap();
            let console = &world.consoles[0];

            for &(boot, _) in &console.started {
                let of_boot = |outcomes: &[(usize, Outcome)]| -> Vec<Outcome> {
                    outcomes
                        .iter()
                        .filter(|(of, _)| *of == boot)
                        .map(|(_, outcome)| outcome.clone())
                        .collect()
                };
                assert!(
                    console.gave_up.contains(&boot)
                        || of_boot(&outcomes) == of_boot(&case.expected),
                    "boot {boot}, {length:?} from datagram {index}\n{}",
                    world.transcript()
                );
            }
        }
    }
}

/// Datagrams from the second start of a kernel on.
fn after_second_start(transcript: &str) -> impl Iterator<Item = &str> {
    transcript
        .lines()
        .filter(|line| line.contains("->") || line.contains("<-"))
        .skip_while(|line| !line.contains("xboxkrnl.exe"))
        .skip(1)
        .skip_while(|line| !line.contains("xboxkrnl.exe"))
}

/// The load of an image that a kernel begins with. Two beacons, the first
/// load and the acknowledgement of the host's answer come before it.
const LAST_OF_FAILED_LOAD: usize = 4;

/// A kernel that ends in the load of an image, and the next one at the same
/// address.
fn failed_load() -> Arc<Mutex<World>> {
    let console = Console::new(
        CONSOLE,
        [
            boot(DHCP, Duration::ZERO, [Step::Load("dash.xex")]),
            boot(DHCP, Duration::ZERO, [Step::Load("xam.xex")]),
        ],
    );
    let faults = Faults {
        cut: Some(LAST_OF_FAILED_LOAD),
        ..Faults::default()
    };

    Arc::new(Mutex::new(World::new(vec![console], faults)))
}

/// The answer to the load of the first kernel is not acknowledged and due
/// again when the next kernel waits in its first load.
#[test]
fn starting_kernel_gets_no_packet_of_the_earlier_session() {
    let world = failed_load();
    let mut client = KdClient::new(SimulatedTransport::discover(
        Arc::clone(&world),
        Duration::ZERO,
    ));
    client.follow_target();
    client.service(seconds(30)).unwrap();

    let transcript = world.lock().unwrap().transcript();
    assert!(transcript.contains("dash.xex"), "{transcript}");
    let first_continue = after_second_start(&transcript)
        .find(|line| line.contains("Continue"))
        .unwrap();
    assert!(
        first_continue.contains("PacketId(0x80000000)"),
        "{transcript}"
    );
}

/// A request for the stop of the first kernel does not reach the next one.
#[test]
fn stop_ends_when_the_next_kernel_starts() {
    let world = failed_load();
    let mut client = KdClient::new(SimulatedTransport::discover(
        Arc::clone(&world),
        Duration::ZERO,
    ));
    client.follow_target();
    client.set_hold_loads(vec!["dash.xex".to_owned()]);
    assert!(client.wait_for_stop(seconds(30)).unwrap());

    while after_second_start(&world.lock().unwrap().transcript())
        .next()
        .is_none()
    {
        assert!(client.stop().is_some());
        client.service(Duration::from_millis(1)).unwrap();
    }

    let error = client.write_memory(0x8004_0000, &[0; 4]).unwrap_err();
    assert!(matches!(error, KdError::NotStopped), "{error:?}");
}

/// The first packet of a kernel is lost each time, and the kernel goes on
/// without a debugger until the host answers its beacon.
#[test]
fn unheard_start_is_served() {
    for lost_start in 0..4 {
        let faults = Faults {
            lost_start: Some(lost_start),
            ..Faults::default()
        };
        let without_first_file = |expected: Vec<(usize, Outcome)>| -> Vec<(usize, Outcome)> {
            // The kernel requests this one at once, before a beacon.
            expected
                .into_iter()
                .filter(|outcome| *outcome != not_mapped(lost_start))
                .collect()
        };

        for (console, expected) in [
            (crashing_console(), outcomes_of_crashing_console()),
            (
                console_at_one_address(),
                outcomes_of_console_at_one_address(),
            ),
        ] {
            let run = Run::new(vec![console], faults.clone());
            assert!(
                without_first_file(run.outcomes(0)) == without_first_file(expected),
                "start {lost_start}\n{}",
                run.transcript()
            );
        }
    }
}

/// The second kernel of a start never reaches the host, which says so once and
/// serves the next start.
#[test]
fn missing_kernel_is_reported() {
    let start = [
        first_stage(APIPA, Duration::ZERO),
        first_stage(DHCP, seconds(90)),
        second_stage(DHCP, []),
    ];
    let run = Run::new(vec![Console::new(CONSOLE, start)], Faults::default());

    assert_eq!(
        run.outcomes(0),
        [
            not_mapped(0),
            served(0, KERNEL),
            not_mapped(1),
            served(1, KERNEL),
            served(2, XAM),
        ]
    );
    assert_eq!(run.warnings(), ["KernelMissing(20s)"]);
}

#[test]
fn served_starts_give_no_warning() {
    for console in [crashing_console(), console_at_one_address()] {
        let run = Run::new(vec![console], Faults::default());
        assert_eq!(run.warnings(), [""; 0], "{}", run.transcript());
    }
}

/// The host hears a kernel only after its first message was given up.
#[test]
fn kernel_heard_late_is_reported() {
    let faults = Faults {
        lost_start: Some(1),
        ..Faults::default()
    };
    let run = Run::new(vec![console_at_one_address()], faults);

    assert_eq!(run.warnings(), [format!("StartUnheard({DHCP})")]);
}

/// The first kernel dies in its first load, and the first packet of the next
/// one is lost.
#[test]
fn unheard_start_after_a_failed_one_is_served() {
    // Two beacons come first.
    const FIRST_LOAD: usize = 2;

    let run = Run::new(
        vec![crashing_console()],
        Faults {
            cut: Some(FIRST_LOAD),
            lost_start: Some(1),
            ..Faults::default()
        },
    );

    assert_eq!(run.outcomes(0), outcomes_of_crashing_console()[2..]);
}

/// The host starts while a kernel runs, which ends without an announcement.
/// The host has not learned which console it is.
#[test]
fn reset_after_attaching_is_served() {
    for (first, second) in [(APIPA, DHCP), (DHCP, DHCP)] {
        // The next kernel starts before and after the old one counts as gone.
        for delay in [0, 30] {
            let console = Console::new(
                CONSOLE,
                [
                    boot(first, Duration::ZERO, [Step::Run(seconds(60)), Step::Reset]),
                    first_stage(second, seconds(delay)),
                ],
            );
            let run = Run::started_at(seconds(40), vec![console], Faults::default());

            assert_eq!(run.outcomes(0), [not_mapped(1), served(1, KERNEL)]);
        }
    }
}

/// The host learns the numbers of a kernel that it did not see start by a
/// reset. The kernel then repeats its stop, which is not another one.
#[test]
fn fault_after_attaching_is_continued_once() {
    let run = |faults| Run::started_at(seconds(40), vec![running_console()], faults);
    let datagrams = run(Faults::default()).datagrams();

    for lost in 0..=datagrams {
        let transcript = run(Faults {
            lost: vec![lost],
            ..Faults::default()
        })
        .transcript();
        // A repeated continue has the same id.
        let continues: BTreeSet<&str> = transcript
            .lines()
            .skip_while(|line| !line.contains("Reset"))
            .take_while(|line| !line.contains("Dump: Collecting"))
            .filter(|line| line.contains("Continue"))
            .collect();

        assert_eq!(continues.len(), 1, "datagram {lost}\n{transcript}");
    }
}

/// Another console starts at any time, also while the served one restarts.
#[test]
fn other_console_is_not_served() {
    for delay in 1..140 {
        let other = Console::new(
            OTHER_CONSOLE,
            [
                first_stage("192.168.1.30:50000", seconds(delay)),
                second_stage("192.168.1.31:50000", crash()),
                first_stage("192.168.1.30:50000", COLD_BOOT),
            ],
        );
        let run = Run::new(vec![crashing_console(), other], Faults::default());

        assert!(
            run.outcomes(0) == outcomes_of_crashing_console(),
            "delay {delay}\n{}",
            run.transcript()
        );
        assert!(
            run.outcomes(1)
                .iter()
                .all(|(_, outcome)| matches!(outcome, Outcome::NotServed { .. })),
            "delay {delay}\n{}",
            run.transcript()
        );
    }
}

/// The other console ran before the host, so its start was not heard. It
/// prints while the served console restarts.
#[test]
fn running_console_is_not_served() {
    let steps = (0..60).flat_map(|_| {
        [
            Step::Run(seconds(4)),
            Step::Print("another console\n"),
            Step::Fetch(XAM),
        ]
    });
    let other = Console::new(
        OTHER_CONSOLE,
        [boot("192.168.1.30:50000", seconds(1), steps)],
    );
    let run = Run::started_at(
        seconds(40),
        vec![running_console(), other],
        Faults::default(),
    );

    assert_eq!(run.outcomes(0), outcomes_of_running_console());
    assert_eq!(run.sent_to("192.168.1.30:50000"), 0);
}

/// The other console gets the address that the served one had.
#[test]
fn other_console_at_the_address_of_the_target_is_not_served() {
    let console = Console::new(
        CONSOLE,
        [
            boot(DHCP, Duration::ZERO, [Step::Fetch(KERNEL), Step::Reset]),
            first_stage(APIPA, seconds(60)),
        ],
    );
    let other = Boot {
        delay: seconds(20),
        ..second_stage(DHCP, [Step::Fetch(KERNEL)])
    };
    let run = Run::new(
        vec![console, Console::new(OTHER_CONSOLE, [other])],
        Faults::default(),
    );

    assert_eq!(
        run.outcomes(0),
        [served(0, KERNEL), not_mapped(1), served(1, KERNEL)]
    );
    assert!(
        run.outcomes(1)
            .iter()
            .all(|(_, outcome)| matches!(outcome, Outcome::NotServed { .. })),
        "{}",
        run.transcript()
    );
}

/// The answer to the last load of the target is not acknowledged when the
/// other console gets the address.
#[test]
fn other_console_gets_no_packet_of_the_session() {
    let other = first_stage(DHCP, seconds(6));
    let run = Run::new(
        vec![
            Console::new(
                CONSOLE,
                [
                    boot(DHCP, Duration::ZERO, [Step::Load("dash.xex")]),
                    first_stage(APIPA, seconds(60)),
                ],
            ),
            Console::new(OTHER_CONSOLE, [other]),
        ],
        Faults {
            cut: Some(LAST_OF_FAILED_LOAD),
            ..Faults::default()
        },
    );

    let transcript = run.transcript();
    assert!(transcript.contains("dash.xex"), "{transcript}");
    assert!(
        after_second_start(&transcript).all(|line| !line.contains(&format!("-> {DHCP}"))),
        "{transcript}"
    );
    assert_eq!(run.outcomes(0), [not_mapped(1), served(1, KERNEL)]);
}

/// The host cannot tell whether the second kernel is of the same console.
#[test]
fn unidentified_console_is_not_followed() {
    for (console, address) in [
        (crashing_console().unknown(), DHCP),
        (console_at_one_address().unknown(), APIPA),
    ] {
        let run = Run::new(vec![console], Faults::default());
        let expected = match address {
            DHCP => outcomes_of_crashing_console()[..2].to_vec(),
            _ => outcomes_of_console_at_one_address(),
        };

        let served: Vec<_> = run.outcomes(0).into_iter().take(expected.len()).collect();
        assert_eq!(served, expected);
        assert_eq!(run.sent_to(address), 0);
    }
}

/// A machine with the hardware address of the console starts like a kernel
/// while the console runs.
#[test]
fn forged_console_waits_while_the_target_runs() {
    let steps = (0..40).flat_map(|_| [Step::Run(seconds(3)), Step::Fetch(XAM)]);
    let console = Console::new(CONSOLE, [boot(DHCP, Duration::ZERO, steps)]);
    let forged = Console::new(CONSOLE, [first_stage(APIPA, seconds(20))]);
    let world = Arc::new(Mutex::new(World::new(
        vec![console, forged],
        Faults::default(),
    )));
    let mut client = KdClient::new(SimulatedTransport::discover(
        Arc::clone(&world),
        Duration::ZERO,
    ));
    client.follow_target();
    client.service(seconds(120)).unwrap();

    let world = world.lock().unwrap();
    let forged: SocketAddr = APIPA.parse().unwrap();
    let sent = world
        .exchanged
        .iter()
        .filter(|exchanged| exchanged.direction == Direction::Sent && exchanged.peer == forged)
        .count();
    assert_eq!(sent, 1, "{}", world.transcript());
    assert!(world.consoles[1].outcomes.is_empty());
}

/// The console loses its power for good at each of its datagrams.
#[test]
fn host_is_quiet_when_nothing_answers() {
    let console = || Console::new(CONSOLE, [first_stage(APIPA, Duration::ZERO)]);
    let datagrams = Run::new(vec![console()], Faults::default()).datagrams();

    for index in 0..datagrams {
        let run = Run::new(
            vec![console()],
            Faults {
                cut: Some(index),
                ..Faults::default()
            },
        );
        let world = run.world.lock().unwrap();
        if world.consoles[0].is_running() {
            continue;
        }

        let last = world
            .exchanged
            .iter()
            .rfind(|exchanged| exchanged.direction == Direction::Received)
            .unwrap()
            .at;
        assert!(
            world.exchanged.last().unwrap().at <= last + seconds(11),
            "datagram {index}"
        );
        // Two waits for each second, and one for each datagram.
        assert!(world.receives as u64 <= 2 * world.elapsed().as_secs() + 2 * datagrams as u64);
    }
}

#[test]
fn fixed_target_stays() {
    let run = Run::with_fixed_target(vec![Console::new(
        CONSOLE,
        [first_stage(APIPA, Duration::ZERO), second_stage(DHCP, [])],
    )]);

    assert_eq!(run.sent_to(DHCP), 0);
    assert_eq!(run.outcomes(0)[1], served(0, KERNEL));
}
