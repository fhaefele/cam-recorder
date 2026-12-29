//! Push the newest Live groups, with at most three unanswered packets.
//! The initial text is the query of an ordinary grid request. The browser
//! acknowledges packets in order, starting at "1". Each acknowledgement
//! lets us make one more request. No producer runs ahead of this window.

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
    for sent in 0..u64::MAX {
        if sent >= WINDOW {
            let expected = (sent - WINDOW + 1).to_string();
            if text(&mut socket).await.as_deref() != Some(expected.as_str()) {
                break;
            }
        }
        let query = grid.query();
        let Ok(Ok(packet)) = timeout(LIMIT, backend.live(&query)).await else {
            break;
        };
        if grid.advance(&packet).is_none() {
            break;
        }
        if !matches!(
            timeout(LIMIT, socket.send(Message::Binary(packet))).await,
            Ok(Ok(()))
        ) {
            break;
        }
    }
}

async fn text(socket: &mut WebSocket) -> Option<String> {
    match timeout(LIMIT, socket.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) if text.len() <= 512 => Some(text.to_string()),
        _ => None,
    }
}

/// Limit the subscription to a single grid, already identified over HTTPS.
/// Only the state version and frame number can advance without a new request.
struct Grid<'a> {
    client: &'a str,
    session: &'a str,
    generation: &'a str,
    seen: u64,
    version: u64,
    options: &'a str,
}

impl<'a> Grid<'a> {
    fn parse(query: &'a str) -> Option<Self> {
        let mut fields = query.splitn(6, '&');
        let client = fields.next()?.strip_prefix("client=")?;
        let session = fields.next()?.strip_prefix("session=")?;
        let generation = fields.next()?.strip_prefix("generation=")?;
        let seen = fields.next()?.strip_prefix("seen=")?.parse().ok()?;
        let version = fields.next()?.strip_prefix("version=")?.parse().ok()?;
        let options = fields.next().unwrap_or_default();
        let id = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-');
        if !id(client)
            || !id(session)
            || generation.parse::<u64>().ok()? == 0
            || !generation.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        let quality = options.strip_prefix("independent=1&").unwrap_or(options);
        if options != "independent=1"
            && !matches!(
                quality,
                "" | "quality=1" | "quality=2" | "quality=4" | "quality=8"
            )
        {
            return None;
        }
        Some(Self {
            client,
            session,
            generation,
            seen,
            version,
            options,
        })
    }

    fn query(&self) -> String {
        let mut query = format!(
            "client={}&session={}&generation={}&seen={}&version={}",
            self.client, self.session, self.generation, self.seen, self.version
        );
        if !self.options.is_empty() {
            query.push('&');
            query.push_str(self.options);
        }
        query
    }

    fn advance(&mut self, packet: &[u8]) -> Option<()> {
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
                || state["is_over"] != false
                || !state["failure"].is_null()
                || !state["focus"]["camera"].is_null()
            {
                return None;
            }
            self.version = state["version"].as_u64()?;
        }
        if !header.get("number")?.is_null() {
            self.seen = header["number"].as_u64().filter(|n| *n > self.seen)?;
        }
        Some(())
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
    fn the_next_poll_follows_the_last_complete_group_and_state() {
        let mut grid = Grid::parse(QUERY).unwrap();
        let state = json!({"generation":"4", "version":9, "is_over":false});
        let mut header = json!({"session":"88-a","generation":"4","state":state,"number":null});
        grid.advance(&packet(header.clone())).unwrap();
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
