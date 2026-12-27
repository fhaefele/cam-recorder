use std::collections::VecDeque;

use crate::command::{Accepted, Command};

const KEPT: usize = 128;

/// The accepted commands of the last time, so that a browser can send one again if it
/// did not get the reply.
#[derive(Clone, Debug, Default)]
pub(crate) struct Receipts(VecDeque<Receipt>);

#[derive(Clone, Debug)]
struct Receipt {
    client: String,
    operation: String,
    command: Command,
    reply: Accepted,
}

pub(crate) enum Known {
    /// It was accepted with this reply.
    Same(Accepted),
    /// The browser used the identifier for another command.
    Other,
}

impl Receipts {
    pub(crate) fn find(&self, client: &str, operation: &str, command: &Command) -> Option<Known> {
        let receipt = self
            .0
            .iter()
            .find(|known| known.client == client && known.operation == operation)?;
        Some(if receipt.command == *command {
            Known::Same(receipt.reply)
        } else {
            Known::Other
        })
    }

    pub(crate) fn add(&mut self, client: &str, operation: &str, command: Command, reply: Accepted) {
        if self.0.len() == KEPT {
            self.0.pop_front();
        }
        self.0.push_back(Receipt {
            client: client.to_owned(),
            operation: operation.to_owned(),
            command,
            reply,
        });
    }
}
