// SPDX-FileCopyrightText: 2026 Mattia Egloff <mattia.egloff@pm.me>
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The contract's canonical fixtures, replayed through linux-hw's command
//! handling with every OS port a fake (ADR-077 items 9 and 10, D-7): CI
//! runners have no radio, camera or notification service, so this proves on
//! each MR that what Core sends reaches the port unchanged and what the port
//! reports reaches Core unchanged. The real ports are proven on the rig.
//! `contract:replay` in `.gitlab-ci.yml` runs this file.

use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{advance, timeout};
use vauchi_contract::executor::InboxLimits;
use vauchi_contract::{
    BleAdvertisementObservation, BleLinkDirection, BleServiceUuid, Command, CommandTarget,
    DirectEndpoint, Event, NotificationSpec, fixtures,
};
use vauchi_linux_hw::{
    Advertising, BleAdvertiser, BleCentral, BleScanner, Central, DirectBackend, DirectSession,
    Discovery, EventSender, ExecuteError, HardwareFailure, HardwareShell, LinkRequests,
    NotificationSession, Notifier, Outbound,
};

/// What the fake peer answers a direct exchange with.
const PEER_PAYLOAD: &[u8] = b"peer payload from the fake link";

fn commands_in(fixture: &str, pointers: &[&str]) -> Vec<Value> {
    let fixture: Value = serde_json::from_str(fixture).expect("a released fixture is JSON");
    pointers
        .iter()
        .flat_map(|pointer| {
            fixture
                .pointer(pointer)
                .and_then(Value::as_array)
                .unwrap_or_else(|| panic!("the fixture has no command list at {pointer}"))
                .clone()
        })
        .collect()
}

/// Every command the contract's released fixtures carry, as Core sends it.
fn fixture_commands() -> Vec<Command> {
    let catalog: Value =
        serde_json::from_str(fixtures::screen_catalog_v1_json()).expect("catalog is JSON");
    let screens = catalog["screens"]
        .as_array()
        .expect("the catalog lists screens")
        .iter()
        .flat_map(|screen| {
            screen["commands"]
                .as_array()
                .expect("each screen lists its commands")
                .clone()
        });
    let presentation = commands_in(
        fixtures::presentation_contract_v1_json(),
        &["/initial_commands", "/effect_commands"],
    );
    let steps: Value = serde_json::from_str(fixtures::presentation_contract_v1_json())
        .expect("presentation contract is JSON");
    let step_commands = steps["steps"]
        .as_array()
        .expect("the presentation contract lists steps")
        .iter()
        .flat_map(|step| {
            step["commands"]
                .as_array()
                .expect("each step lists its commands")
                .clone()
        });
    let prepared = commands_in(fixtures::prepared_ble_v1_json(), &["/commands"]);
    screens
        .chain(presentation)
        .chain(step_commands)
        .chain(prepared)
        .map(|value| {
            serde_json::from_value(value.clone()).unwrap_or_else(|error| {
                panic!("the contract rejects its own fixture {value}: {error}")
            })
        })
        .collect()
}

fn hardware_commands(variant: &str) -> Vec<Command> {
    fixture_commands()
        .into_iter()
        .filter(|command| command.target() == CommandTarget::Hardware)
        .filter(|command| command.variant_name() == variant)
        .collect()
}

const fn limits(events: usize, event_bytes: usize) -> InboxLimits {
    InboxLimits {
        operations: NonZeroUsize::new(1).unwrap(),
        events: NonZeroUsize::new(events).unwrap(),
        event_bytes: NonZeroUsize::new(event_bytes).unwrap(),
    }
}

fn peer_seen() -> Event {
    Event::BleAdvertisementObserved(
        BleAdvertisementObservation::new(
            "fixture-peer".into(),
            -40,
            vec![BleServiceUuid::Uuid16([0xAB, 0xCD])],
        )
        .expect("a valid observation"),
    )
}

type Native<'a> = Pin<Box<dyn Future<Output = Result<(), HardwareFailure>> + Send + 'a>>;

/// Reports one peer for any scan and keeps scanning.
struct FakeDiscovery(UnboundedSender<String>);

impl Discovery for FakeDiscovery {
    fn scan(&self, service_uuid: String, mut events: EventSender) -> Native<'_> {
        Box::pin(async move {
            self.0.send(service_uuid).expect("the replay listens");
            events
                .send(peer_seen())
                .await
                .map_err(|_| HardwareFailure::Failed)?;
            std::future::pending().await
        })
    }
}

/// Advertises whatever it is given until withdrawn.
struct FakeAdvertising(UnboundedSender<(String, Vec<u8>)>);

impl Advertising for FakeAdvertising {
    fn advertise(
        &self,
        service_uuid: String,
        payload: Vec<u8>,
        _: Outbound,
        _: EventSender,
    ) -> Native<'_> {
        Box::pin(async move {
            self.0
                .send((service_uuid, payload))
                .expect("the replay listens");
            std::future::pending().await
        })
    }
}

/// Every dial succeeds; the link stays up until the shell drops it.
struct FakeCentral(UnboundedSender<String>);

impl Central for FakeCentral {
    fn connect(
        &self,
        device_id: String,
        mut requests: LinkRequests,
        mut events: EventSender,
    ) -> Native<'_> {
        Box::pin(async move {
            self.0.send(device_id.clone()).expect("the replay listens");
            events
                .send(Event::BleConnected {
                    device_id,
                    direction: BleLinkDirection::Outbound,
                })
                .await
                .map_err(|_| HardwareFailure::Failed)?;
            while requests.next().await.is_some() {}
            Ok(())
        })
    }
}

type Exchange = (DirectEndpoint, Vec<u8>, bool);

/// The peer at any endpoint answers with `PEER_PAYLOAD`.
struct FakeDirect(UnboundedSender<Exchange>);

impl DirectBackend for FakeDirect {
    fn exchange(
        &self,
        endpoint: &DirectEndpoint,
        payload: &[u8],
        is_initiator: bool,
    ) -> Result<Vec<u8>, String> {
        self.0
            .send((endpoint.clone(), payload.to_vec(), is_initiator))
            .expect("the replay listens");
        Ok(PEER_PAYLOAD.to_vec())
    }
}

/// Shows every notification; nobody clicks one.
struct FakeNotifier(UnboundedSender<NotificationSpec>);

impl Notifier for FakeNotifier {
    fn post(
        &self,
        notification: NotificationSpec,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            self.0.send(notification).expect("the replay listens");
            Ok(())
        })
    }

    fn activations(
        &self,
        _: tokio::sync::mpsc::Sender<String>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

/// A camera the shell holds so `SwitchCamera` meets a running camera
/// session; nothing in the fixtures opens it.
#[cfg(feature = "qr-decode")]
struct FakeCamera;

#[cfg(feature = "qr-decode")]
impl vauchi_linux_hw::CameraBackend for FakeCamera {
    fn open(
        &self,
        _: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Box<dyn vauchi_linux_hw::CameraFrames>, String> {
        Err("the replay opens no camera".into())
    }
}

/// What each fake port was asked to do, in order.
struct PortCalls {
    scans: UnboundedReceiver<String>,
    advertisements: UnboundedReceiver<(String, Vec<u8>)>,
    dials: UnboundedReceiver<String>,
    exchanges: UnboundedReceiver<Exchange>,
    notifications: UnboundedReceiver<NotificationSpec>,
}

/// linux-hw's shell with a fake behind every port the fixtures reach.
fn replay_shell() -> (HardwareShell, PortCalls) {
    let runtime = Handle::current();
    let (scan, scans) = unbounded_channel();
    let (advertise, advertisements) = unbounded_channel();
    let (dial, dials) = unbounded_channel();
    let (exchange, exchanges) = unbounded_channel();
    let (notify, notifications) = unbounded_channel();
    let shell = HardwareShell::new()
        .with_scanner(
            BleScanner::with_backend(
                Arc::new(FakeDiscovery(scan)),
                runtime.clone(),
                limits(64, 2048),
            )
            .unwrap(),
        )
        .with_advertiser(
            BleAdvertiser::with_backend(
                Arc::new(FakeAdvertising(advertise)),
                runtime.clone(),
                limits(64, 4096),
            )
            .unwrap(),
        )
        .with_central(
            BleCentral::with_backend(
                Arc::new(FakeCentral(dial)),
                runtime.clone(),
                limits(64, 4096),
            )
            .unwrap(),
        )
        .with_direct(
            DirectSession::with_backend(
                Arc::new(FakeDirect(exchange)),
                runtime.clone(),
                limits(4, 1 << 17),
            )
            .unwrap(),
        )
        .with_notifications(NotificationSession::with_backend(
            Arc::new(FakeNotifier(notify)),
            runtime.clone(),
        ));
    #[cfg(feature = "qr-decode")]
    let shell = shell.with_camera(
        vauchi_linux_hw::CameraSession::with_backend(
            Arc::new(FakeCamera),
            runtime,
            limits(16, 1 << 16),
        )
        .unwrap(),
    );
    (
        shell,
        PortCalls {
            scans,
            advertisements,
            dials,
            exchanges,
            notifications,
        },
    )
}

// @internal — the replay covers every hardware command the fixtures carry.
#[test]
fn the_fixtures_hardware_commands_are_the_ones_this_replay_runs() {
    let mut inventory = BTreeMap::new();
    for command in fixture_commands() {
        if command.target() == CommandTarget::Hardware {
            *inventory.entry(command.variant_name()).or_insert(0) += 1;
        }
    }

    assert_eq!(
        inventory,
        BTreeMap::from([
            ("BleConnect", 1),
            ("BleStartAdvertising", 4),
            ("BleStartScanning", 3),
            ("DirectSend", 1),
            ("PostNotification", 1),
            ("ScheduleWakeup", 2),
            ("SwitchCamera", 2),
        ]),
        "a contract bump changed the fixtures' hardware commands; replay the new ones here"
    );
}

// @internal
#[tokio::test]
async fn each_fixture_scan_reaches_discovery_and_its_observation_reaches_core() {
    for command in hardware_commands("BleStartScanning") {
        let Command::BleStartScanning { service_uuid } = command.clone() else {
            unreachable!()
        };
        let (mut shell, mut calls) = replay_shell();

        assert_eq!(shell.execute(command), Ok(()));

        assert_eq!(calls.scans.recv().await, Some(service_uuid));
        assert_eq!(shell.next_event().await, Some(peer_seen()));
        shell.shutdown().await.unwrap();
    }
}

// @internal
#[tokio::test]
async fn each_fixture_advertisement_reaches_the_peripheral_port_unchanged() {
    for command in hardware_commands("BleStartAdvertising") {
        let Command::BleStartAdvertising {
            service_uuid,
            payload,
            ..
        } = command.clone()
        else {
            unreachable!()
        };
        let (mut shell, mut calls) = replay_shell();

        assert_eq!(shell.execute(command), Ok(()));

        assert_eq!(
            calls.advertisements.recv().await,
            Some((service_uuid, payload))
        );
        assert_eq!(shell.pop(), None);
        shell.shutdown().await.unwrap();
    }
}

// @internal
#[tokio::test]
async fn each_fixture_dial_reaches_the_central_port_and_its_link_reaches_core() {
    for command in hardware_commands("BleConnect") {
        let Command::BleConnect { device_id, .. } = command.clone() else {
            unreachable!()
        };
        let (mut shell, mut calls) = replay_shell();

        assert_eq!(shell.execute(command), Ok(()));

        assert_eq!(calls.dials.recv().await, Some(device_id.clone()));
        assert_eq!(
            shell.next_event().await,
            Some(Event::BleConnected {
                device_id,
                direction: BleLinkDirection::Outbound,
            })
        );
        shell.shutdown().await.unwrap();
    }
}

// @internal
#[tokio::test]
async fn each_fixture_direct_send_reaches_its_endpoint_and_the_peers_payload_reaches_core() {
    for command in hardware_commands("DirectSend") {
        let Command::DirectSend {
            payload,
            is_initiator,
            endpoint,
        } = command.clone()
        else {
            unreachable!()
        };
        let (mut shell, mut calls) = replay_shell();

        assert_eq!(shell.execute(command), Ok(()));

        assert_eq!(
            shell.next_event().await,
            Some(Event::DirectPayloadReceived {
                data: PEER_PAYLOAD.to_vec()
            })
        );
        assert_eq!(
            calls.exchanges.recv().await,
            Some((endpoint, payload, is_initiator))
        );
        shell.shutdown().await.unwrap();
    }
}

// @internal
#[tokio::test]
async fn each_fixture_notification_reaches_the_notifier_as_core_prepared_it() {
    for command in hardware_commands("PostNotification") {
        let Command::PostNotification { notification } = command.clone() else {
            unreachable!()
        };
        let (mut shell, mut calls) = replay_shell();

        assert_eq!(shell.execute(command), Ok(()));

        assert_eq!(calls.notifications.recv().await, Some(notification));
        assert_eq!(shell.pop(), None);
        shell.shutdown().await.unwrap();
    }
}

// @internal — tokio's paused clock, not the wall clock, measures the delay.
#[tokio::test(start_paused = true)]
async fn each_fixture_wakeup_fires_once_at_its_exact_delay() {
    for command in hardware_commands("ScheduleWakeup") {
        let Command::ScheduleWakeup { delay_millis, .. } = command.clone() else {
            unreachable!()
        };
        let delay = u64::from(delay_millis);
        let (mut shell, _calls) = replay_shell();

        assert_eq!(shell.execute(command), Ok(()));

        let early = timeout(Duration::from_millis(delay - 1), shell.next_event()).await;
        assert!(early.is_err(), "fired before {delay} ms: {early:?}");
        let due = timeout(Duration::from_millis(1), shell.next_event()).await;
        assert_eq!(due, Ok(Some(Event::WakeupFired)));
        advance(Duration::from_secs(60)).await;
        assert_eq!(shell.pop(), None, "one schedule fires once");
        shell.shutdown().await.unwrap();
    }
}

// @internal — linux-hw has no camera switch, even with a camera session: the
// shell reports nothing for it, as for any command it cannot run
// (src/shell.rs `Unsupported`).
#[tokio::test]
async fn the_fixtures_camera_switches_are_unsupported_on_linux() {
    for command in hardware_commands("SwitchCamera") {
        let (mut shell, _calls) = replay_shell();

        assert_eq!(shell.execute(command), Err(ExecuteError::Unsupported));
        assert_eq!(shell.pop(), None);
        shell.shutdown().await.unwrap();
    }
}

// @internal — Core routes these to the display shell (ADR-077 item 4).
#[tokio::test]
async fn the_hardware_shell_runs_none_of_the_fixtures_display_commands() {
    let (mut shell, _calls) = replay_shell();
    let display: Vec<Command> = fixture_commands()
        .into_iter()
        .filter(|command| command.target() == CommandTarget::Display)
        .collect();
    assert!(!display.is_empty());

    for command in display {
        let name = command.variant_name();
        assert_eq!(
            shell.execute(command),
            Err(ExecuteError::Unsupported),
            "{name}"
        );
    }
    assert_eq!(shell.pop(), None);
    shell.shutdown().await.unwrap();
}
