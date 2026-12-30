//! Push the newest Live groups, with at most three unanswered packets.
//! The initial text is the query of an ordinary grid request. The browser
//! acknowledges packets in order, starting at "1". Auto may append a new
//! reduction factor, e.g. "1:2". Each acknowledgement lets us make just
//! one more request. No producer runs ahead of this window.

use crate::Backend;
use axum::extract::ws::{Message, WebSocket};
use serde_json::Value;
use std::time::Duration;
use tokio::time::timeout;

/// Also enforced when collecting the loopback response. Larger groups use HTTP.
pub(crate) const MAX_PACKET: usize = 4 << 20;
const WINDOW: u64 = 3;
const LIMIT: Duration = Duration::from_secs(3);

pub(crate) async fn serve(mut socket: WebSocket, backend: Backend) {
    // Drop the socket on every error. The page asks for its last confirmed
    // state over HTTPS. There is no shared stream or pending work to cancel.
    let Some(first) = text(&mut socket).await else {
        return;
    };
    let Some(mut grid) = Grid::parse(&first) else {
        return;
    };
    let Ok(mut live) = backend.live() else {
        return;
    };
    for sent in 0..u64::MAX {
        if sent >= WINDOW {
            let Some(reply) = text(&mut socket).await else {
                break;
            };
            if !grid.acknowledge(sent - WINDOW + 1, &reply) {
                break;
            }
        }
        let query = grid.query();
        let Ok(Ok(packet)) = timeout(LIMIT, live.next(&query)).await else {
            break;
        };
        let Some(delivery) = grid.advance(&packet) else {
            break;
        };
        if !matches!(
            timeout(LIMIT, socket.send(Message::Binary(packet))).await,
            Ok(Ok(()))
        ) {
            break;
        }
        if delivery == Delivery::Last {
            // The browser drops queued packets on disconnect. It acknowledges
            // each consumed group on the next read, but after seeing the final
            // status it closes instead. Give the whole window one deadline.
            drop(live);
            let _ = timeout(LIMIT, async {
                for expected in outstanding(sent + 1) {
                    let Some(reply) = text(&mut socket).await else {
                        break;
                    };
                    if !grid.acknowledge(expected, &reply) {
                        break;
                    }
                }
            })
            .await;
            return;
        }
    }
}

fn outstanding(sent: u64) -> std::ops::RangeInclusive<u64> {
    sent.saturating_sub(WINDOW) + 1..=sent
}

async fn text(socket: &mut WebSocket) -> Option<String> {
    match timeout(LIMIT, socket.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) if text.len() <= 512 => Some(text.to_string()),
        _ => None,
    }
}

fn factor(value: &str) -> Option<u8> {
    match value {
        "1" => Some(1),
        "2" => Some(2),
        "4" => Some(4),
        "8" => Some(8),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Delivery {
    More,
    Last,
}

/// Limit the subscription to a single grid, already identified over HTTPS.
struct Grid<'a> {
    client: &'a str,
    session: &'a str,
    generation: &'a str,
    seen: u64,
    version: u64,
    independent: bool,
    quality: Option<u8>,
}

impl<'a> Grid<'a> {
    fn parse(query: &'a str) -> Option<Self> {
        let mut fields = query.split('&');
        let client = fields.next()?.strip_prefix("client=")?;
        let session = fields.next()?.strip_prefix("session=")?;
        let generation = fields.next()?.strip_prefix("generation=")?;
        let seen = fields.next()?.strip_prefix("seen=")?.parse().ok()?;
        let version = fields.next()?.strip_prefix("version=")?.parse().ok()?;
        let mut options = fields.peekable();
        let independent = options.next_if_eq(&"independent=1").is_some();
        let quality = match options.next() {
            Some(field) => Some(factor(field.strip_prefix("quality=")?)?),
            None => None,
        };
        let id = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-');
        if !id(client)
            || !id(session)
            || generation.parse::<u64>().ok()? == 0
            || !generation.bytes().all(|c| c.is_ascii_digit())
            || options.next().is_some()
        {
            return None;
        }
        Some(Self {
            client,
            session,
            generation,
            seen,
            version,
            independent,
            quality,
        })
    }

    /// Keep the grid and the credit window fixed. A change affects only
    /// subsequent polls, never the complete groups already in flight.
    fn acknowledge(&mut self, expected: u64, message: &str) -> bool {
        let expected = expected.to_string();
        let Some((number, requested)) = message.split_once(':') else {
            return message == expected;
        };
        let Some(next) = factor(requested) else {
            return false;
        };
        if number != expected || self.quality.is_none() {
            return false;
        }
        self.quality = Some(next);
        true
    }

    fn query(&self) -> String {
        let mut query = format!(
            "client={}&session={}&generation={}&seen={}&version={}",
            self.client, self.session, self.generation, self.seen, self.version
        );
        if self.independent {
            query.push_str("&independent=1");
        }
        if let Some(quality) = self.quality {
            query.push_str("&quality=");
            query.push_str(&quality.to_string());
        }
        query
    }

    fn advance(&mut self, packet: &[u8]) -> Option<Delivery> {
        if packet.len() > MAX_PACKET {
            return None;
        }
        let length = u32::from_be_bytes(packet.get(..4)?.try_into().ok()?) as usize;
        if length > 128 << 10 {
            return None;
        }
        let header: Value = serde_json::from_slice(packet.get(4..)?.get(..length)?).ok()?;
        if header["session"] != self.session
            || header["generation"] != self.generation
            || header["viewport"]["mode"] == "native"
        {
            return None;
        }
        if let Some(state) = header.get("state") {
            if state["generation"] != self.generation
                || !state["failure"].is_null()
                || !state["focus"]["camera"].is_null()
            {
                return None;
            }
            let version = state["version"].as_u64()?;
            if state["is_over"].as_bool()? {
                // A recorder stop publishes a new state without any images.
                // Only relay that exact packet. An explicit null outcome means
                // the recorder did not say how the session ended.
                return (version > self.version
                    && packet.len() == 4 + length
                    && header.get("number")?.is_null()
                    && header.get("display_version")?.is_null()
                    && header.get("capture_rate_hz")?.is_null()
                    && state.get("failure")?.is_null()
                    && header["waited_ms"].as_f64()? >= 0.0
                    && header["parts"].as_array()?.is_empty()
                    && header["cameras"].as_array()?.is_empty()
                    && matches!(state.get("outcome")?, Value::Null | Value::Object(_)))
                .then_some(Delivery::Last);
            }
            self.version = version;
        }
        if !header.get("number")?.is_null() {
            self.seen = header["number"].as_u64().filter(|n| *n > self.seen)?;
        }
        Some(Delivery::More)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const QUERY: &str = "client=ab-12&session=88-a&generation=4&seen=23&version=6";

    fn packet(header: Value) -> Vec<u8> {
        let header = header.to_string();
        let mut bytes = (header.len() as u32).to_be_bytes().to_vec();
        bytes.extend(header.as_bytes());
        bytes
    }

    #[test]
    fn only_a_fixed_grid_can_be_subscribed_to() {
        for options in [
            "",
            "&independent=1",
            "&quality=2",
            "&independent=1&quality=8",
        ] {
            let query = format!("{QUERY}{options}");
            assert_eq!(Grid::parse(&query).unwrap().query(), query);
        }
        for options in [
            "&client=x",
            "&quality=3",
            "&compare=camera1",
            "&crop=x",
            "&quality=1&quality=2",
        ] {
            assert!(Grid::parse(&format!("{QUERY}{options}")).is_none());
        }
        assert!(Grid::parse(&QUERY.replace("ab-12", "a\r\n")).is_none());
        assert!(Grid::parse(&QUERY.replace("88-a", "")).is_none());
    }

    #[test]
    fn only_ordered_auto_acknowledgements_can_adjust_the_next_grid() {
        let mut original = Grid::parse(QUERY).unwrap();
        assert!(original.acknowledge(1, "1"));
        assert!(!original.acknowledge(2, "2:4"));
        assert_eq!(original.query(), QUERY);

        let query = format!("{QUERY}&independent=1&quality=1");
        let mut auto = Grid::parse(&query).unwrap();
        for bad in ["2:4", "01:2", "1:0", "1:3", "1:02", "1:2:4", "1:2&crop=x"] {
            assert!(!auto.acknowledge(1, bad));
            assert_eq!(auto.query(), query);
        }
        for (number, factor) in [(1, 2), (2, 4), (3, 8), (4, 1)] {
            assert!(auto.acknowledge(number, &format!("{number}:{factor}")));
            assert_eq!(
                auto.query(),
                format!("{QUERY}&independent=1&quality={factor}")
            );
        }
        assert!(auto.acknowledge(5, "5"));
        assert_eq!(auto.query(), query);
    }

    #[test]
    fn the_next_poll_follows_the_last_complete_group_and_state() {
        let mut grid = Grid::parse(QUERY).unwrap();
        let state = json!({"generation":"4", "version":9, "is_over":false});
        let mut header = json!({"session":"88-a","generation":"4","state":state,"number":null});
        assert_eq!(grid.advance(&packet(header.clone())), Some(Delivery::More));
        assert_eq!(grid.query(), QUERY.replace("version=6", "version=9"));
        header.as_object_mut().unwrap().remove("state");
        header["number"] = 41.into();
        let frame = packet(header);
        grid.advance(&frame).unwrap();
        assert!(grid.query().ends_with("seen=41&version=9"));
        assert!(grid.advance(&frame).is_none());
        assert!(grid.advance(&frame[..frame.len() - 1]).is_none());
        assert!(grid.advance(&vec![0; MAX_PACKET + 1]).is_none());
    }

    #[test]
    fn only_a_fresh_complete_status_can_end_a_stream() {
        let end = json!({
            "session":"88-a", "generation":"4", "number":null, "waited_ms":2,
            "display_version":null, "capture_rate_hz":null, "parts":[], "cameras":[],
            "state":{"generation":"4", "version":7, "is_over":true, "failure":null,
                "outcome":{"title":"Stopped by operator", "is_failure":false, "cause":null,
                    "accepted":1,"saved_valid":1,"saved_invalid":0,"incomplete":0,
                    "publication_failures":0,"rejected":0}}
        });
        let mut grid = Grid::parse(QUERY).unwrap();
        assert_eq!(grid.advance(&packet(end.clone())), Some(Delivery::Last));
        let mut failed = end.clone();
        let outcome = &mut failed["state"]["outcome"];
        outcome["title"] = "Publication failed".into();
        outcome["is_failure"] = true.into();
        outcome["saved_valid"] = 0.into();
        outcome["publication_failures"] = 1.into();
        assert_eq!(grid.advance(&packet(failed)), Some(Delivery::Last));
        let mut unknown = end.clone();
        unknown["state"]["outcome"] = Value::Null;
        assert_eq!(grid.advance(&packet(unknown.clone())), Some(Delivery::Last));
        unknown["state"].as_object_mut().unwrap().remove("outcome");
        assert!(grid.advance(&packet(unknown)).is_none());
        for (field, invalid) in [
            ("/session", json!("88-b")),
            ("/generation", json!("3")),
            ("/state/generation", json!("5")),
            ("/state/version", json!(6)),
            ("/state/failure", json!("preview failed")),
            ("/state/outcome", json!(true)),
            ("/number", json!(24)),
            ("/waited_ms", json!(-1)),
            ("/display_version", json!(2)),
            ("/capture_rate_hz", json!(60)),
            ("/parts", json!([1])),
            ("/cameras", json!([{}])),
        ] {
            let mut bad = end.clone();
            *bad.pointer_mut(field).unwrap() = invalid;
            assert!(grid.advance(&packet(bad)).is_none(), "{field}");
        }
        let mut extra = packet(end);
        extra.push(0);
        assert!(grid.advance(&extra).is_none());
    }

    #[test]
    fn the_final_window_includes_only_credits_not_already_consumed() {
        assert_eq!(outstanding(1), 1..=1);
        assert_eq!(outstanding(2), 1..=2);
        assert_eq!(outstanding(3), 1..=3);
        assert_eq!(outstanding(5), 3..=5);
    }

    #[test]
    fn changes_requiring_new_browser_input_leave_the_stream() {
        for field in [
            json!({"session":"99-a"}),
            json!({"generation":"5"}),
            json!({"viewport":{"mode":"native"}}),
            json!({"state":{"generation":"4","version":7,"is_over":true}}),
            json!({"state":{"generation":"4","version":7,"is_over":false,"focus":{"camera":"camera1"}}}),
        ] {
            let mut header = json!({"session":"88-a","generation":"4","number":24});
            header
                .as_object_mut()
                .unwrap()
                .extend(field.as_object().unwrap().clone());
            assert!(
                Grid::parse(QUERY)
                    .unwrap()
                    .advance(&packet(header))
                    .is_none()
            );
        }
    }
}
