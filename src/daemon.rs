//! The statime PTP daemon for windows

use std::{
    future::Future,
    path::PathBuf,
    pin::{pin, Pin},
    sync::RwLock,
};

use clap::Parser;
use rand::{rngs::StdRng, SeedableRng};
use statime::{
    config::{ClockIdentity, ClockQuality, InstanceConfig, SdoId, TimePropertiesDS, TimeSource},
    filters::{KalmanConfiguration, KalmanFilter},
    port::{
        is_message_buffer_compatible, InBmca, Port, PortAction, PortActionIterator,
        TimestampContext, MAX_DATA_LEN,
    },
    time::Time,
    Clock, OverlayClock, PtpInstance, PtpInstanceState, SharedClock,
};
use tokio::{
    sync::mpsc::{Receiver, Sender},
    time::Sleep,
};

use crate::{
    clock::{PortTimestampToTime, WindowsClock},
    config::{HardwareClock, NetworkMode},
    initialize_logging_parse_config,
    interface::InterfaceInfo,
    observer::ObservableInstanceState,
    socket::{
        open_ipv4_event_socket, open_ipv4_general_socket, open_ipv6_event_socket,
        open_ipv6_general_socket, PtpSocket, PtpTargetAddress, TimestampMode,
    },
    tlvforwarder::TlvForwarder,
};

trait PortClock:
    Clock<Error = <WindowsClock as Clock>::Error> + PortTimestampToTime + Send + Sync
{
    fn clone_box(&self) -> Box<dyn PortClock>;
}
impl PortClock for WindowsClock {
    fn clone_box(&self) -> Box<dyn PortClock> {
        Box::new(self.clone())
    }
}
impl PortClock for SharedClock<OverlayClock<WindowsClock>> {
    fn clone_box(&self) -> Box<dyn PortClock> {
        Box::new(self.clone())
    }
}
type BoxedClock = Box<dyn PortClock>;
type SharedOverlayClock = SharedClock<OverlayClock<WindowsClock>>;

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
pub struct Args {
    /// Configuration file to use, defaults to
    /// %ProgramData%\statime\statime.toml
    #[clap(long = "config", short = 'c')]
    config_file: Option<PathBuf>,
}

pin_project_lite::pin_project! {
    struct Timer {
        #[pin]
        timer: Sleep,
        running: bool,
    }
}

impl Timer {
    fn new() -> Self {
        Timer {
            timer: tokio::time::sleep(std::time::Duration::from_secs(0)),
            running: false,
        }
    }

    fn reset(self: Pin<&mut Self>, duration: std::time::Duration) {
        let this = self.project();
        this.timer.reset(tokio::time::Instant::now() + duration);
        *this.running = true;
    }
}

impl Future for Timer {
    type Output = ();

    fn poll(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.project();
        if *this.running {
            let result = this.timer.poll(cx);
            if result != std::task::Poll::Pending {
                *this.running = false;
            }
            result
        } else {
            std::task::Poll::Pending
        }
    }
}

#[derive(Debug, Clone)]
enum SystemClock {
    Windows(WindowsClock),
    Overlay(SharedOverlayClock),
}
impl SystemClock {
    fn clone_boxed(&self) -> BoxedClock {
        match self {
            Self::Windows(clock) => Box::new(clock.clone()),
            Self::Overlay(clock) => Box::new(clock.clone()),
        }
    }
}

/// Print an error for a problem the user needs to fix, and stop.
fn fatal(message: impl std::fmt::Display) -> ! {
    log::error!("{message}");
    std::process::exit(1);
}

pub async fn main() {
    let args = Args::parse();

    let config = initialize_logging_parse_config(
        &args.config_file.unwrap_or_else(crate::default_config_path),
    );

    // The default resolution of timers on windows is rather coarse (15.6 ms), which
    // adds unneeded jitter to the timing of our messages.
    // Safety: always safe to call, and we want this for the lifetime of the process
    unsafe { windows_sys::Win32::Media::timeBeginPeriod(1) };

    let interfaces = config
        .ports
        .iter()
        .map(|port| match port.interface.lookup() {
            Ok(interface) => interface,
            Err(e) => fatal(e),
        })
        .collect::<Vec<_>>();

    let clock_identity = config.identity.unwrap_or_else(|| {
        ClockIdentity(get_clock_id(&interfaces).unwrap_or_else(|| {
            fatal(
                "could not determine a clock identity from the configured interfaces, please \
                 configure one using the identity option",
            )
        }))
    });

    log::info!("Clock identity: {}", hex::encode(clock_identity.0));

    let instance_config = InstanceConfig {
        clock_identity,
        priority_1: config.priority1,
        priority_2: config.priority2,
        domain_number: config.domain,
        slave_only: config.slave_only,
        sdo_id: SdoId::try_from(config.sdo_id).expect("sdo-id should be between 0 and 4095"),
        path_trace: config.path_trace,
        clock_quality: ClockQuality::default(),
    };

    let time_properties_ds =
        TimePropertiesDS::new_arbitrary_time(false, false, TimeSource::InternalOscillator);

    WindowsClock::set_tai_offset(config.tai_offset);

    let system_clock = if config.virtual_system_clock {
        SystemClock::Overlay(SharedClock::new(OverlayClock::new(WindowsClock::CLOCK_TAI)))
    } else {
        if let Err(e) = WindowsClock::enable_adjustment_privilege() {
            fatal(format!(
                "Unable to get permission to adjust the system clock: {e}. Run statime as \
                 administrator, or enable the virtual-system-clock option to leave the system \
                 clock untouched."
            ));
        }
        SystemClock::Windows(WindowsClock::CLOCK_TAI)
    };

    // Leak to get a static reference, the ptp instance will be around for the rest
    // of the program anyway
    let instance = Box::leak(Box::new(PtpInstance::new(
        instance_config,
        time_properties_ds,
    )));

    // The observer for the metrics exporter
    let (instance_state_sender, instance_state_receiver) =
        tokio::sync::watch::channel(ObservableInstanceState {
            default_ds: instance.default_ds(),
            current_ds: instance.current_ds(None),
            parent_ds: instance.parent_ds(),
            time_properties_ds: instance.time_properties_ds(),
            path_trace_ds: instance.path_trace_ds(),
            port_ds: vec![],
        });
    crate::observer::spawn(&config, instance_state_receiver).await;

    let (bmca_notify_sender, bmca_notify_receiver) = tokio::sync::watch::channel(false);

    let mut main_task_senders = Vec::with_capacity(config.ports.len());
    let mut main_task_receivers = Vec::with_capacity(config.ports.len());

    let mut ports = Vec::with_capacity(config.ports.len());

    let tlv_forwarder = TlvForwarder::new();

    for (port_config, interface) in config.ports.into_iter().zip(interfaces) {
        let network_mode = port_config.network_mode;

        // There is no interface for hardware timestamping of packets on windows, so
        // all we can offer is the timestamping done in software by the network stack.
        match port_config.hardware_clock {
            HardwareClock::Auto => {
                log::info!("No hardware clock found, falling back to software timestamping");
            }
            HardwareClock::None => {}
            HardwareClock::Required | HardwareClock::Specific(_) => fatal(format!(
                "Interface {:?}: hardware clocks are not supported on windows",
                interface.name
            )),
        }

        if !interface.up {
            log::warn!("Interface {:?} is not connected", interface.name);
        }

        let port_clock = system_clock.clone_boxed();

        let rng = StdRng::from_entropy();
        let port = instance.add_port(
            port_config.into(),
            KalmanConfiguration::default(),
            port_clock.clone_box(),
            rng,
        );

        let (main_task_sender, port_task_receiver) = tokio::sync::mpsc::channel(1);
        let (port_task_sender, main_task_receiver) = tokio::sync::mpsc::channel(1);

        // We can't send the port yet, since that may start running on the port,
        // inhibiting write access to the instance and making it impossible to
        // create more ports.
        ports.push(port);
        main_task_senders.push(main_task_sender);
        main_task_receivers.push(main_task_receiver);

        let open_error = |kind: &str, e: std::io::Error| -> ! {
            fatal(format!(
                "Could not open {kind} socket on interface {:?}: {e}",
                interface.name
            ))
        };

        match network_mode {
            NetworkMode::Ipv4 => {
                let event_socket =
                    open_ipv4_event_socket(&interface).unwrap_or_else(|e| open_error("event", e));
                let general_socket = open_ipv4_general_socket(&interface)
                    .unwrap_or_else(|e| open_error("general", e));
                log_timestamp_mode(&interface, &event_socket);

                tokio::spawn(port_task::<std::net::SocketAddrV4>(
                    port_task_receiver,
                    port_task_sender,
                    event_socket,
                    general_socket,
                    bmca_notify_receiver.clone(),
                    tlv_forwarder.duplicate(),
                    port_clock,
                ));
            }
            NetworkMode::Ipv6 => {
                let event_socket =
                    open_ipv6_event_socket(&interface).unwrap_or_else(|e| open_error("event", e));
                let general_socket = open_ipv6_general_socket(&interface)
                    .unwrap_or_else(|e| open_error("general", e));
                log_timestamp_mode(&interface, &event_socket);

                tokio::spawn(port_task::<std::net::SocketAddrV6>(
                    port_task_receiver,
                    port_task_sender,
                    event_socket,
                    general_socket,
                    bmca_notify_receiver.clone(),
                    tlv_forwarder.duplicate(),
                    port_clock,
                ));
            }
            NetworkMode::Ethernet => fatal(format!(
                "Interface {:?}: the ethernet network mode is not supported on windows, use ipv4 \
                 or ipv6 instead",
                interface.name
            )),
        }
    }

    // Drop the forwarder so we don't keep an unneeded subscriber.
    drop(tlv_forwarder);

    // All ports created, so we can start running them.
    for (i, port) in ports.into_iter().enumerate() {
        main_task_senders[i]
            .send(port)
            .await
            .expect("space in channel buffer");
    }

    run(
        instance,
        bmca_notify_sender,
        instance_state_sender,
        main_task_receivers,
        main_task_senders,
    )
    .await
}

fn log_timestamp_mode(interface: &InterfaceInfo, event_socket: &PtpSocket) {
    log::info!(
        "Interface {:?}: {}",
        interface.name,
        match event_socket.timestamp_mode() {
            TimestampMode::Kernel => "using timestamps from the network adapter driver",
            TimestampMode::Userspace =>
                "network adapter does not timestamp packets, using timestamps taken by statime",
            TimestampMode::None => "not using timestamps",
        }
    );
}

async fn run(
    instance: &'static PtpInstance<KalmanFilter, RwLock<PtpInstanceState>>,
    bmca_notify_sender: tokio::sync::watch::Sender<bool>,
    instance_state_sender: tokio::sync::watch::Sender<ObservableInstanceState>,
    mut main_task_receivers: Vec<Receiver<BmcaPort>>,
    main_task_senders: Vec<Sender<BmcaPort>>,
) -> ! {
    // run bmca over all of the ports at the same time. The ports don't perform
    // their normal actions at this time: bmca is stop-the-world!
    let mut bmca_timer = pin!(Timer::new());

    loop {
        // reset bmca timer
        bmca_timer.as_mut().reset(instance.bmca_interval());

        // wait until the next BMCA
        bmca_timer.as_mut().await;

        // notify all the ports that they need to stop what they're doing
        bmca_notify_sender
            .send(true)
            .expect("Bmca notification failed");

        let mut bmca_ports = Vec::with_capacity(main_task_receivers.len());
        let mut mut_bmca_ports = Vec::with_capacity(main_task_receivers.len());

        for receiver in main_task_receivers.iter_mut() {
            bmca_ports.push(receiver.recv().await.unwrap());
        }

        // have all ports so deassert stop
        bmca_notify_sender
            .send(false)
            .expect("Bmca notification failed");

        for mut_bmca_port in bmca_ports.iter_mut() {
            mut_bmca_ports.push(mut_bmca_port);
        }

        instance.bmca(&mut mut_bmca_ports);

        // Update instance state for observability
        // We don't care if isn't anybody on the other side
        let _ = instance_state_sender.send(ObservableInstanceState {
            default_ds: instance.default_ds(),
            current_ds: instance.current_ds(
                mut_bmca_ports
                    .iter()
                    .filter_map(|v| v.port_current_ds_contribution())
                    .next(),
            ),
            parent_ds: instance.parent_ds(),
            time_properties_ds: instance.time_properties_ds(),
            path_trace_ds: instance.path_trace_ds(),
            port_ds: mut_bmca_ports.iter().map(|v| v.port_ds()).collect(),
        });

        drop(mut_bmca_ports);

        for (port, sender) in bmca_ports.into_iter().zip(main_task_senders.iter()) {
            sender.send(port).await.unwrap();
        }
    }
}

type BmcaPort = Port<
    'static,
    InBmca,
    Option<Vec<ClockIdentity>>,
    StdRng,
    BoxedClock,
    KalmanFilter,
    RwLock<PtpInstanceState>,
>;

// the Port task
//
// This task waits for a new port (in the bmca state) to arrive on its Receiver.
// It will then move the port into the running state, and process actions. When
// the task is notified of a BMCA, it will stop running, move the port into the
// bmca state, and send it on its Sender
async fn port_task<A: PtpTargetAddress>(
    mut port_task_receiver: Receiver<BmcaPort>,
    port_task_sender: Sender<BmcaPort>,
    mut event_socket: PtpSocket,
    mut general_socket: PtpSocket,
    mut bmca_notify: tokio::sync::watch::Receiver<bool>,
    mut tlv_forwarder: TlvForwarder,
    clock: BoxedClock,
) {
    let mut timers = Timers {
        port_sync_timer: pin!(Timer::new()),
        port_announce_timer: pin!(Timer::new()),
        port_announce_timeout_timer: pin!(Timer::new()),
        delay_request_timer: pin!(Timer::new()),
        filter_update_timer: pin!(Timer::new()),
    };

    loop {
        let port_in_bmca = port_task_receiver.recv().await.unwrap();

        // handle post-bmca actions
        let (mut port, actions) = port_in_bmca.end_bmca();

        let mut pending_timestamp = handle_actions::<A>(
            actions,
            &mut event_socket,
            &mut general_socket,
            &mut timers,
            &tlv_forwarder,
            &clock,
        )
        .await;

        while let Some((context, timestamp)) = pending_timestamp {
            pending_timestamp = handle_actions::<A>(
                port.handle_send_timestamp(context, timestamp),
                &mut event_socket,
                &mut general_socket,
                &mut timers,
                &tlv_forwarder,
                &clock,
            )
            .await;
        }

        let mut event_buffer = [0; MAX_DATA_LEN];
        let mut general_buffer = [0; 2048];

        loop {
            let mut actions = tokio::select! {
                result = event_socket.recv(&mut event_buffer) => match result {
                    Ok(packet) => {
                        if !is_message_buffer_compatible(&event_buffer[..packet.bytes_read]) {
                            // do not spam with missing timestamp error in mixed-version PTPv1+v2 networks
                            PortActionIterator::empty()
                        } else if let Some(timestamp) = packet.timestamp {
                            log::trace!("Recv timestamp: {:?}", packet.timestamp);
                            port.handle_event_receive(&event_buffer[..packet.bytes_read], clock.port_timestamp_to_time(timestamp))
                        } else {
                            log::error!("Missing recv timestamp");
                            PortActionIterator::empty()
                        }
                    }
                    Err(error) => panic!("Error receiving: {error:?}"),
                },
                result = general_socket.recv(&mut general_buffer) => match result {
                    Ok(packet) => port.handle_general_receive(&general_buffer[..packet.bytes_read]),
                    Err(error) => panic!("Error receiving: {error:?}"),
                },
                () = &mut timers.port_announce_timer => {
                    port.handle_announce_timer(&mut tlv_forwarder)
                },
                () = &mut timers.port_sync_timer => {
                    port.handle_sync_timer()
                },
                () = &mut timers.port_announce_timeout_timer => {
                    port.handle_announce_receipt_timer()
                },
                () = &mut timers.delay_request_timer => {
                    port.handle_delay_request_timer()
                },
                () = &mut timers.filter_update_timer => {
                    port.handle_filter_update_timer()
                },
                result = bmca_notify.wait_for(|v| *v) => match result {
                    Ok(_) => break,
                    Err(error) => panic!("Error on bmca notify: {error:?}"),
                }
            };

            loop {
                let pending_timestamp = handle_actions::<A>(
                    actions,
                    &mut event_socket,
                    &mut general_socket,
                    &mut timers,
                    &tlv_forwarder,
                    &clock,
                )
                .await;

                // there might be more actions to handle based on the current action
                actions = match pending_timestamp {
                    Some((context, timestamp)) => port.handle_send_timestamp(context, timestamp),
                    None => break,
                };
            }
        }

        let port_in_bmca = port.start_bmca();
        port_task_sender.send(port_in_bmca).await.unwrap();
    }
}

struct Timers<'a> {
    port_sync_timer: Pin<&'a mut Timer>,
    port_announce_timer: Pin<&'a mut Timer>,
    port_announce_timeout_timer: Pin<&'a mut Timer>,
    delay_request_timer: Pin<&'a mut Timer>,
    filter_update_timer: Pin<&'a mut Timer>,
}

async fn handle_actions<A: PtpTargetAddress>(
    actions: PortActionIterator<'_>,
    event_socket: &mut PtpSocket,
    general_socket: &mut PtpSocket,
    timers: &mut Timers<'_>,
    tlv_forwarder: &TlvForwarder,
    clock: &BoxedClock,
) -> Option<(TimestampContext, Time)> {
    let mut pending_timestamp = None;

    for action in actions {
        match action {
            PortAction::SendEvent {
                context,
                data,
                link_local,
            } => {
                // send timestamp of the send
                let time = event_socket
                    .send_to(
                        data,
                        if link_local {
                            A::PDELAY_EVENT
                        } else {
                            A::PRIMARY_EVENT
                        },
                    )
                    .await
                    .expect("Failed to send event message");

                // anything we send later will have a later pending (send) timestamp
                if let Some(time) = time {
                    log::trace!("Send timestamp {:?}", time);
                    pending_timestamp = Some((context, clock.port_timestamp_to_time(time)));
                } else {
                    log::error!("Missing send timestamp");
                }
            }
            PortAction::SendGeneral { data, link_local } => {
                general_socket
                    .send_to(
                        data,
                        if link_local {
                            A::PDELAY_GENERAL
                        } else {
                            A::PRIMARY_GENERAL
                        },
                    )
                    .await
                    .expect("Failed to send general message");
            }
            PortAction::ResetAnnounceTimer { duration } => {
                timers.port_announce_timer.as_mut().reset(duration);
            }
            PortAction::ResetSyncTimer { duration } => {
                timers.port_sync_timer.as_mut().reset(duration);
            }
            PortAction::ResetDelayRequestTimer { duration } => {
                timers.delay_request_timer.as_mut().reset(duration);
            }
            PortAction::ResetAnnounceReceiptTimer { duration } => {
                timers.port_announce_timeout_timer.as_mut().reset(duration);
            }
            PortAction::ResetFilterUpdateTimer { duration } => {
                timers.filter_update_timer.as_mut().reset(duration);
            }
            PortAction::ForwardTLV { tlv } => {
                tlv_forwarder.forward(tlv.into_owned());
            }
        }
    }

    pending_timestamp
}

/// Derive a clock identity from the hardware address of one of the interfaces
fn get_clock_id(interfaces: &[InterfaceInfo]) -> Option<[u8; 8]> {
    for mac in interfaces.iter().filter_map(|interface| interface.mac) {
        // Ignore multicast and locally administered mac addresses
        if mac[0] & 0x3 == 0 && mac.iter().any(|x| *x != 0) {
            let f = |i| mac.get(i).copied().unwrap_or_default();
            return Some(std::array::from_fn(f));
        }
    }

    None
}
