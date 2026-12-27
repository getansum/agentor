//! One command is outstanding per window. Intermediate streaming updates are not receipts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Navigation,
    RemoteRename,
    Rewind,
    Submit,
    Other,
}

#[derive(Default)]
pub struct Delivery(Option<(u64, Origin)>);

impl Delivery {
    pub fn pending(&self) -> bool {
        self.0.is_some()
    }
    /// Register only after the adapter accepted the command.
    pub fn sent(&mut self, ack: u64, origin: Origin) {
        debug_assert!(!self.pending());
        self.0 = Some((ack.wrapping_add(1), origin));
    }
    pub fn receive(&mut self, ack: u64) -> Option<Origin> {
        if self.0?.0 == ack {
            self.0.take().map(|(_, origin)| origin)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Delivery, Origin};
    #[test]
    fn stream_updates_cannot_confirm_a_submission() {
        let mut delivery = Delivery::default();
        delivery.sent(7, Origin::Submit);
        assert_eq!(delivery.receive(7), None);
        assert!(delivery.pending());
        assert_eq!(delivery.receive(8), Some(Origin::Submit));
        assert_eq!(delivery.receive(8), None);
        assert!(!delivery.pending());
    }
}
