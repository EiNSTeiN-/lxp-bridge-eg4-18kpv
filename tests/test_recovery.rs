mod common;
use common::*;

use lxp::inverter::ChannelData as InverterData;
use lxp::packet::{DeviceFunction, TranslatedData};
use std::time::Duration;
use tokio::time::timeout;

fn two_inverters() -> (ConfigWrapper, config::Inverter, config::Inverter) {
    let config = Factory::example_config_wrapped();
    config.influx_mut().enabled = false;
    config.set_databases(vec![]);
    let mut slow = Factory::inverter();
    slow.publish_holdings_on_connect = Some(true);
    let mut healthy = slow.clone();
    healthy.datalog = "3333333333".parse().unwrap();
    healthy.serial = "6666666666".parse().unwrap();
    healthy.publish_holdings_on_connect = Some(false);
    config.set_inverters(vec![slow.clone(), healthy.clone()]);
    (config, slow, healthy)
}

fn holding(inverter: &config::Inverter, register: u16) -> Packet {
    Packet::TranslatedData(TranslatedData {
        datalog: inverter.datalog(),
        inverter: inverter.serial(),
        device_function: DeviceFunction::ReadHold,
        register,
        values: vec![22, 6],
    })
}

async fn next_message(receiver: &mut broadcast::Receiver<mqtt::ChannelData>) -> mqtt::Message {
    match timeout(Duration::from_millis(500), receiver.recv())
        .await
        .unwrap()
        .unwrap()
    {
        mqtt::ChannelData::Message(message) => message,
        other => panic!("unexpected message {:?}", other),
    }
}

async fn startup_probe(complete_reply: bool) {
    let (config, mut inverter, healthy) = two_inverters();
    inverter.probe_telemetry_on_connect = Some(true);
    config.set_inverters(vec![inverter.clone(), healthy]);
    let channels = Channels::new();
    let coordinator = Coordinator::new(config, channels.clone());
    let mut outgoing = channels.to_inverter.subscribe();
    let mut mqtt = channels.to_mqtt.subscribe();
    let assertions = async {
        channels
            .from_inverter
            .send(InverterData::Connected(inverter.datalog()))
            .unwrap();
        let Packet::TranslatedData(input) =
            unwrap_inverter_channeldata_packet(outgoing.recv().await.unwrap())
        else {
            panic!("expected a translated input request");
        };
        assert_eq!(input.datalog(), inverter.datalog());
        assert_eq!(input.device_function, DeviceFunction::ReadInput);
        assert_eq!(input.register, 0);
        assert_eq!(input.values, 127_u16.to_le_bytes());
        let mut reply = input;
        reply.values = vec![0; if complete_reply { 254 } else { 2 }];
        channels
            .from_inverter
            .send(InverterData::Packet(Packet::TranslatedData(reply)))
            .unwrap();
        if !complete_reply {
            let Packet::TranslatedData(mut input) =
                unwrap_inverter_channeldata_packet(outgoing.recv().await.unwrap())
            else {
                panic!("expected a translated fallback request");
            };
            assert_eq!(input.device_function, DeviceFunction::ReadInput);
            assert_eq!(input.register, 1);
            assert_eq!(input.values, 1_u16.to_le_bytes());
            input.values = vec![0; 2];
            channels
                .from_inverter
                .send(InverterData::Packet(Packet::TranslatedData(input)))
                .unwrap();
        } else {
            let topic = format!("{}/input/p_pv/parsed", inverter.datalog());
            loop {
                let message = next_message(&mut mqtt).await;
                if message.topic == topic {
                    assert_eq!(message.payload, "0");
                    break;
                }
            }
        }
        let Packet::TranslatedData(holding) =
            unwrap_inverter_channeldata_packet(outgoing.recv().await.unwrap())
        else {
            panic!("expected a translated holding request");
        };
        assert_eq!(holding.device_function, DeviceFunction::ReadHold);
    };
    let (result, assertions) = tokio::join!(coordinator.start(), async {
        let result = timeout(Duration::from_secs(1), assertions).await;
        coordinator.stop();
        result
    });
    result.unwrap();
    assertions.unwrap();
}

#[tokio::test]
async fn startup_probe_publishes_complete_telemetry_before_holding_reads() {
    startup_probe(true).await;
}

#[tokio::test]
async fn startup_probe_tries_a_small_read_after_a_short_reply() {
    startup_probe(false).await;
}

#[tokio::test]
async fn missed_poll_reopens_only_the_silent_inverter_connection() {
    let (config, mut silent, healthy) = two_inverters();
    silent.telemetry_poll_interval = Some(4);
    config.set_inverters(vec![silent.clone(), healthy.clone()]);
    let channels = Channels::new();
    for inverter in [&silent, &healthy] {
        let statuses = &channels.inverter_status;
        statuses.register(inverter);
        statuses.connecting(inverter.datalog());
        statuses.connected(inverter.datalog());
        statuses.initialization(
            inverter.datalog(),
            1,
            lxp::status::InitializationState::Ready,
            None,
        );
    }
    let coordinator = Coordinator::new(config, channels.clone());
    let mut outgoing = channels.to_inverter.subscribe();
    let assertions = async {
        // Model a sample received by a probe after the previous scheduled poll.
        // The new poll should still reconnect if its own request gets no reply.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        channels.inverter_status.packet_received(silent.datalog(), true);
        let Packet::TranslatedData(request) =
            unwrap_inverter_channeldata_packet(outgoing.recv().await.unwrap())
        else {
            panic!("expected a translated telemetry request");
        };
        assert_eq!(request.datalog(), silent.datalog());
        assert_eq!(request.device_function, DeviceFunction::ReadInput);
        assert_eq!(request.values, 127_u16.to_le_bytes());
        // Leave the request unanswered but the connection state connected.
        assert_eq!(
            outgoing.recv().await.unwrap(),
            InverterData::Disconnect(silent.datalog())
        );
        assert_eq!(
            channels.inverter_status.snapshot()[&healthy.datalog()].state,
            lxp::status::ConnectionState::Connected
        );
    };
    let (result, assertions) = tokio::join!(coordinator.start(), async {
        let result = timeout(Duration::from_secs(9), assertions).await;
        coordinator.stop();
        result
    });
    result.unwrap();
    assertions.unwrap();
}

#[tokio::test]
async fn initialization_wait_does_not_block_other_inverter_telemetry() {
    let (config, slow, healthy) = two_inverters();
    let channels = Channels::new();
    let coordinator = Coordinator::new(config, channels.clone());
    let mut outgoing = channels.to_inverter.subscribe();
    let mut mqtt = channels.to_mqtt.subscribe();
    let assertions = async {
        channels
            .from_inverter
            .send(InverterData::Connected(slow.datalog()))
            .unwrap();
        // Wait until initialization really is waiting for an unanswered request.
        let request = timeout(Duration::from_millis(500), outgoing.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            unwrap_inverter_channeldata_packet(request).datalog(),
            slow.datalog()
        );
        channels
            .from_inverter
            .send(InverterData::Packet(holding(&healthy, 12)))
            .unwrap();
        let message = next_message(&mut mqtt).await;
        assert_eq!(message.topic, format!("{}/hold/12", healthy.datalog()));
        // Reconnecting repeatedly must not stall telemetry or leak initializers.
        for _ in 0..3 {
            channels
                .from_inverter
                .send(InverterData::Disconnect(slow.datalog()))
                .unwrap();
            channels
                .from_inverter
                .send(InverterData::Connected(slow.datalog()))
                .unwrap();
            let _ = timeout(Duration::from_millis(500), outgoing.recv())
                .await
                .unwrap()
                .unwrap();
            channels
                .from_inverter
                .send(InverterData::Packet(holding(&healthy, 12)))
                .unwrap();
            assert_eq!(
                next_message(&mut mqtt).await.topic,
                format!("{}/hold/12", healthy.datalog())
            );
        }
        coordinator.stop();
    };
    let (result, ()) = tokio::join!(coordinator.start(), assertions);
    result.unwrap();
}

#[tokio::test]
async fn healthy_commands_continue_while_another_inverter_waits() {
    let (config, slow, healthy) = two_inverters();
    let channels = Channels::new();
    let coordinator = Coordinator::new(config, channels.clone());
    let mut outgoing = channels.to_inverter.subscribe();
    let mut mqtt = channels.to_mqtt.subscribe();
    let assertions = async {
        channels
            .from_mqtt
            .send(mqtt::ChannelData::Message(mqtt::Message {
                topic: "cmd/all/read/hold/12".into(),
                retain: false,
                payload: String::new(),
            }))
            .unwrap();
        let mut targets = Vec::new();
        for _ in 0..2 {
            let request = timeout(Duration::from_millis(500), outgoing.recv())
                .await
                .unwrap()
                .unwrap();
            targets.push(unwrap_inverter_channeldata_packet(request).datalog());
        }
        assert!(targets.contains(&slow.datalog()));
        assert!(targets.contains(&healthy.datalog()));
        channels
            .from_inverter
            .send(InverterData::Packet(holding(&healthy, 12)))
            .unwrap();
        loop {
            let message = next_message(&mut mqtt).await;
            if message.topic.starts_with("result/") {
                assert_eq!(
                    message.topic,
                    format!("result/{}/read/hold/12", healthy.datalog())
                );
                assert_eq!(message.payload, "OK");
                break;
            }
        }
        channels
            .from_mqtt
            .send(mqtt::ChannelData::Message(mqtt::Message {
                topic: format!("cmd/{}/read/hold/13", healthy.datalog()),
                retain: false,
                payload: String::new(),
            }))
            .unwrap();
        let request = timeout(Duration::from_millis(500), outgoing.recv())
            .await
            .unwrap()
            .unwrap();
        let packet = unwrap_inverter_channeldata_packet(request);
        assert_eq!(packet.datalog(), healthy.datalog());
        assert_eq!(packet.register(), 13);
        coordinator.stop();
    };
    let (result, ()) = tokio::join!(coordinator.start(), assertions);
    result.unwrap();
}

#[tokio::test]
async fn coordinator_recovers_after_broadcast_overflow() {
    let (config, _, healthy) = two_inverters();
    let channels = Channels::new();
    let coordinator = Coordinator::new(config, channels.clone());
    let mut mqtt = channels.to_mqtt.subscribe();
    let assertions = async {
        for _ in 0..3000 {
            channels
                .from_inverter
                .send(InverterData::Packet(Packet::Heartbeat(
                    lxp::packet::Heartbeat {
                        datalog: healthy.datalog(),
                    },
                )))
                .unwrap();
        }
        channels
            .from_inverter
            .send(InverterData::Packet(holding(&healthy, 12)))
            .unwrap();
        assert_eq!(
            next_message(&mut mqtt).await.topic,
            format!("{}/hold/12", healthy.datalog())
        );
        coordinator.stop();
    };
    let (result, ()) = tokio::join!(coordinator.start(), assertions);
    result.unwrap();
}

#[tokio::test]
async fn unavailable_storage_does_not_stop_mqtt_telemetry() {
    let (config, _, healthy) = two_inverters();
    config.influx_mut().enabled = true;
    config.set_databases(vec![config::Database {
        enabled: true,
        url: "sqlite::memory:".into(),
    }]);
    let channels = Channels::new();
    let coordinator = Coordinator::new(config, channels.clone());
    let mut mqtt = channels.to_mqtt.subscribe();
    let assertions = async {
        channels
            .from_inverter
            .send(InverterData::Packet(Packet::TranslatedData(
                TranslatedData {
                    datalog: healthy.datalog(),
                    inverter: healthy.serial(),
                    device_function: DeviceFunction::ReadInput,
                    register: 0,
                    values: vec![1; 254],
                },
            )))
            .unwrap();
        assert!(next_message(&mut mqtt)
            .await
            .topic
            .starts_with(&healthy.datalog().to_string()));
        coordinator.stop();
    };
    let (result, ()) = tokio::join!(coordinator.start(), assertions);
    result.unwrap();
}

#[tokio::test]
async fn failed_connection_without_coordinator_keeps_retrying_and_can_stop() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut entry = Factory::inverter();
    entry.host = "127.0.0.1".into();
    entry.port = listener.local_addr().unwrap().port();
    drop(listener); // Refuse the first TCP connection.
    let config = Factory::example_config_wrapped();
    config.set_inverters(vec![entry.clone()]);
    let channels = Channels::new();
    let inverter = Inverter::new(config, &entry, channels.clone());
    let assertions = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let status = channels.inverter_status.snapshot()[&entry.datalog()].clone();
        assert_eq!(status.state, lxp::status::ConnectionState::Disconnected);
        assert_eq!(status.connection_attempts, 1);
        assert!(status.last_error.is_some());
        inverter.stop();
    };
    timeout(Duration::from_millis(500), async {
        let (result, ()) = tokio::join!(inverter.start(), assertions);
        result.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn coordinator_supports_all_inverters_disabled() {
    let (config, _, _) = two_inverters();
    config.set_inverters(vec![]);
    let coordinator = Coordinator::new(config, Channels::new());
    let assertions = async {
        tokio::task::yield_now().await;
        coordinator.stop();
    };
    let (result, ()) = tokio::join!(coordinator.start(), assertions);
    result.unwrap();
}

#[tokio::test]
async fn commands_for_one_inverter_remain_ordered() {
    let (config, _, healthy) = two_inverters();
    let channels = Channels::new();
    let coordinator = Coordinator::new(config, channels.clone());
    let mut outgoing = channels.to_inverter.subscribe();
    let assertions = async {
        for register in [12, 13] {
            channels
                .from_mqtt
                .send(mqtt::ChannelData::Message(mqtt::Message {
                    topic: format!("cmd/{}/read/hold/{}", healthy.datalog(), register),
                    retain: false,
                    payload: String::new(),
                }))
                .unwrap();
        }
        let request = outgoing.recv().await.unwrap();
        assert_eq!(unwrap_inverter_channeldata_packet(request).register(), 12);
        assert!(timeout(Duration::from_millis(50), outgoing.recv())
            .await
            .is_err());
        channels
            .from_inverter
            .send(InverterData::Packet(holding(&healthy, 12)))
            .unwrap();
        let request = timeout(Duration::from_millis(500), outgoing.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unwrap_inverter_channeldata_packet(request).register(), 13);
        coordinator.stop();
    };
    let (result, ()) = tokio::join!(coordinator.start(), assertions);
    result.unwrap();
}
