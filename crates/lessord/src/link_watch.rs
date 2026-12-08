//! 直连网卡链路状态监听（拔线 → 换插下一台机器自动感知）。
//!
//! 现场笔记本一根网线逐台连接 B200 时，最可靠的物理换机信号是本地网卡的
//! 链路断开与重新接通（`Link Down → Link Up`）：
//!
//! - **拔线（`Up → Down / Missing`）**：立即将该作用域的租约在线状态标为离线，
//!   避免上一台机器还亮着绿灯误导人。
//! - **插到下一台（`Down / Missing → Up`）**：自动对当前作用域已有租约跑一轮
//!   亚秒级在线探测，并在 2.5 秒后再补一轮（兼容 BMC 链路自协商与 DHCP 续租窗口）。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use lessor_core::ScopeId;
use lessor_net::LinkState;
use tracing::info;

use crate::state::AppState;

const POLL_INTERVAL: Duration = Duration::from_millis(1500);
const RECONNECT_SETTLE: Duration = Duration::from_millis(400);
const RECONNECT_FOLLOWUP: Duration = Duration::from_millis(2500);
const PROBE_TIMEOUT: Duration = Duration::from_millis(450);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObservedLink {
    Up,
    Down,
    Missing,
    Unknown,
}

impl From<Option<LinkState>> for ObservedLink {
    fn from(value: Option<LinkState>) -> Self {
        match value {
            None => Self::Missing,
            Some(LinkState::Up) => Self::Up,
            Some(LinkState::Down) => Self::Down,
            Some(LinkState::Unknown) => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkTransition {
    Disconnected,
    Reconnected,
}

fn detect_transition(prev: Option<ObservedLink>, current: ObservedLink) -> Option<LinkTransition> {
    match (prev?, current) {
        (ObservedLink::Up, ObservedLink::Down | ObservedLink::Missing) => {
            Some(LinkTransition::Disconnected)
        }
        (ObservedLink::Down | ObservedLink::Missing, ObservedLink::Up) => {
            Some(LinkTransition::Reconnected)
        }
        _ => None,
    }
}

pub async fn run(state: AppState) {
    let mut prev: HashMap<ScopeId, ObservedLink> = HashMap::new();

    loop {
        tokio::time::sleep(POLL_INTERVAL).await;

        let targets = state.discovery_targets().await;
        if targets.is_empty() {
            prev.clear();
            continue;
        }

        let Ok(Ok(ifaces)) = tokio::task::spawn_blocking(lessor_net::interfaces).await else {
            continue;
        };

        let active_scopes: HashSet<ScopeId> = targets.iter().map(|(id, _)| *id).collect();
        prev.retain(|id, _| active_scopes.contains(id));

        for (scope_id, target) in targets {
            let found = ifaces
                .iter()
                .find(|iface| iface.ipv4.iter().any(|c| c.addr == target.addr))
                .map(|iface| iface.link_state);
            let current = ObservedLink::from(found);
            let previous = prev.insert(scope_id, current);

            match detect_transition(previous, current) {
                Some(LinkTransition::Disconnected) => {
                    info!(
                        %scope_id,
                        server_ip = %target.addr,
                        "检测到直连网卡链路断开，将当前作用域租约标为离线"
                    );
                    state.mark_scope_leases_offline(scope_id).await;
                }
                Some(LinkTransition::Reconnected) => {
                    info!(
                        %scope_id,
                        server_ip = %target.addr,
                        "检测到直连网卡链路重新接通，自动探测当前在线设备"
                    );
                    let st = state.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(RECONNECT_SETTLE).await;
                        let _ = st.probe_leases(Some(scope_id), PROBE_TIMEOUT).await;
                        st.schedule_scope_probe(scope_id, RECONNECT_FOLLOWUP);
                    });
                }
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_observation_never_triggers_a_transition() {
        for cur in [
            ObservedLink::Up,
            ObservedLink::Down,
            ObservedLink::Missing,
            ObservedLink::Unknown,
        ] {
            assert_eq!(detect_transition(None, cur), None);
        }
    }

    #[test]
    fn cable_unplug_and_replug_emit_disconnect_then_reconnect() {
        assert_eq!(
            detect_transition(Some(ObservedLink::Up), ObservedLink::Down),
            Some(LinkTransition::Disconnected)
        );
        assert_eq!(
            detect_transition(Some(ObservedLink::Up), ObservedLink::Missing),
            Some(LinkTransition::Disconnected)
        );
        assert_eq!(
            detect_transition(Some(ObservedLink::Down), ObservedLink::Up),
            Some(LinkTransition::Reconnected)
        );
        assert_eq!(
            detect_transition(Some(ObservedLink::Missing), ObservedLink::Up),
            Some(LinkTransition::Reconnected)
        );
    }

    #[test]
    fn unknown_and_steady_states_do_not_flap() {
        assert_eq!(
            detect_transition(Some(ObservedLink::Up), ObservedLink::Up),
            None
        );
        assert_eq!(
            detect_transition(Some(ObservedLink::Down), ObservedLink::Down),
            None
        );
        assert_eq!(
            detect_transition(Some(ObservedLink::Unknown), ObservedLink::Up),
            None
        );
        assert_eq!(
            detect_transition(Some(ObservedLink::Up), ObservedLink::Unknown),
            None
        );
    }
}
