//! Presentation state for choosing a usable model before opening the workspace.
#[derive(Default)]
pub struct Connection {
    pub models: Vec<String>,
    pub selected: Option<String>,
    pub connected: bool,
    pub busy: bool,
    pub error: Option<String>,
}

impl Connection {
    pub fn start(&mut self) -> bool {
        if self.busy {
            return false;
        }
        self.busy = true;
        self.error = None;
        true
    }

    pub fn catalog(&mut self, connected: bool, models: Vec<String>) {
        self.busy = false;
        self.connected = connected;
        self.selected = self.selected.take().filter(|key| models.contains(key));
        if self.selected.is_none() && models.len() == 1 {
            self.selected = models.first().cloned();
        }
        self.models = models;
    }

    pub fn opened_model(&self) -> Option<&str> {
        (!self.busy).then_some(self.selected.as_deref()).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::Connection;

    #[test]
    fn empty_or_pending_catalog_cannot_open_workspace() {
        let mut view = Connection::default();
        assert!(view.start());
        assert!(!view.start());
        view.catalog(true, vec![]);
        assert!(view.connected);
        assert_eq!(view.opened_model(), None);
        view.catalog(true, vec!["ollama/model".into()]);
        assert_eq!(view.opened_model(), Some("ollama/model"));
        assert!(view.start());
        assert_eq!(view.opened_model(), None);
        view.catalog(true, vec!["a".into(), "b".into()]);
        assert_eq!(view.opened_model(), None);
        view.selected = Some("b".into());
        view.catalog(true, vec!["a".into(), "b".into()]);
        assert_eq!(view.opened_model(), Some("b"));
    }
}
