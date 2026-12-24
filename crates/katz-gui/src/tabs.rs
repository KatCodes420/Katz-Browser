use super::*;

/// Stable identity for one tab within a browser window.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct TabId(u64);

impl TabId {
    pub(super) fn get(self) -> u64 {
        self.0
    }
}

/// A page and all state that must remain independent when the user switches tabs.
pub(super) struct BrowserTab {
    pub(super) session: KatzBrowserSession,
    pub(super) renderer: Renderer,
    pub(super) renderer_state: IsolatedRendererState,
    pub(super) isolated_video_audio: IsolatedHtmlVideoAudio,
    pub(super) video: Option<LocalVideoPlayback>,
    pub(super) _audio: Option<LocalAudioPlayback>,
    pub(super) pending_remote_audio: Option<Receiver<Result<Option<LocalAudioPlayback>, String>>>,
    pub(super) html_video_players: HashMap<usize, LocalVideoPlayback>,
    pub(super) pending_html_video_requests: HashMap<u64, usize>,
    pub(super) queued_html_video_sources: VecDeque<(usize, String)>,
    pub(super) toolbar: BrowserToolbar,
    pub(super) is_new_tab: bool,
    pub(super) input_dispatcher: RendererInputDispatcher,
    pub(super) history: Vec<String>,
    pub(super) history_index: usize,
    pub(super) layout: Option<LayoutTree>,
    pub(super) styles: Option<ComputedStyles>,
    pub(super) dragging_scrollbar: Option<ScrollbarDrag>,
    pub(super) dragging_video_timeline: Option<(usize, bool)>,
    pub(super) touch_video_play_button: Option<(usize, bool)>,
    pub(super) touch_input: TouchInputState,
    pub(super) renderer_touch_drag_active: bool,
    pub(super) title: String,
}

impl BrowserTab {
    pub(super) fn new_blank(
        font_bytes: &[u8],
        isolated_renderer: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let session = KatzBrowserSession::new()?;
        let renderer = Renderer::from_font_bytes(font_bytes.to_vec())?;
        let media_budget = RendererHtmlVideoMediaBudget::default();

        let mut toolbar = BrowserToolbar::new(String::new(), "New tab".to_owned());
        toolbar.address_focused = true;

        Ok(Self {
            session,
            renderer,
            renderer_state: IsolatedRendererState::new(isolated_renderer, None),
            isolated_video_audio: IsolatedHtmlVideoAudio::new(media_budget),
            video: None,
            _audio: None,
            pending_remote_audio: None,
            html_video_players: HashMap::new(),
            pending_html_video_requests: HashMap::new(),
            queued_html_video_sources: VecDeque::new(),
            toolbar,
            is_new_tab: true,
            input_dispatcher: RendererInputDispatcher::default(),
            history: Vec::new(),
            history_index: 0,
            layout: None,
            styles: None,
            dragging_scrollbar: None,
            dragging_video_timeline: None,
            touch_video_play_button: None,
            touch_input: TouchInputState::default(),
            renderer_touch_drag_active: false,
            title: "Katz Browser — New tab".to_owned(),
        })
    }
}

struct TabSlot<T> {
    id: TabId,
    value: T,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TabInsertError {
    IdExhausted,
    #[cfg(test)]
    NoActiveTab,
}

pub(super) enum TabCloseResult<T> {
    Closed(T),
    LastTab,
    NotFound,
}

/// Tracks tab order and inactive tab states. KatzGui stores the active value
/// separately as a direct field for borrow-safe access by the rendering/input code.
pub(super) struct TabCollection<T> {
    order: Vec<TabId>,
    inactive: Vec<TabSlot<T>>,
    active_id: Option<TabId>,
    next_id: u64,
}

impl<T> TabCollection<T> {
    pub(super) fn new() -> Self {
        Self {
            order: vec![TabId(1)],
            inactive: Vec::new(),
            active_id: Some(TabId(1)),
            next_id: 2,
        }
    }

    fn allocate_id(&mut self) -> Result<TabId, TabInsertError> {
        let id = TabId(self.next_id);
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or(TabInsertError::IdExhausted)?;
        Ok(id)
    }

    /// Adds an inactive tab immediately after the active tab in tab order.
    #[cfg(test)]
    pub(super) fn insert_background(&mut self, value: T) -> Result<TabId, TabInsertError> {
        let active_id = self.active_id.ok_or(TabInsertError::NoActiveTab)?;
        let insertion_index = self
            .order
            .iter()
            .position(|id| *id == active_id)
            .map(|index| index + 1)
            .ok_or(TabInsertError::NoActiveTab)?;

        let id = self.allocate_id()?;
        self.order.insert(insertion_index, id);
        self.inactive.push(TabSlot { id, value });
        Ok(id)
    }

    /// Creates and activates a new tab, retaining the previous active state.
    pub(super) fn insert_active(
        &mut self,
        value: T,
        active: &mut T,
    ) -> Result<TabId, TabInsertError> {
        let id = self.allocate_id()?;

        if let Some(old_id) = self.active_id {
            let insertion_index = self
                .order
                .iter()
                .position(|candidate| *candidate == old_id)
                .map(|index| index + 1)
                .unwrap_or(self.order.len());

            let previous = std::mem::replace(active, value);
            self.inactive.push(TabSlot {
                id: old_id,
                value: previous,
            });
            self.order.insert(insertion_index, id);
        } else {
            *active = value;
            self.order.push(id);
        }

        self.active_id = Some(id);
        Ok(id)
    }

    /// Switches the active value with an inactive tab while preserving both.
    pub(super) fn activate(&mut self, id: TabId, active: &mut T) -> bool {
        if self.active_id == Some(id) {
            return true;
        }

        if !self.order.contains(&id) {
            return false;
        }

        let Some(old_id) = self.active_id else {
            return false;
        };

        let Some(position) = self.inactive.iter().position(|tab| tab.id == id) else {
            return false;
        };

        let mut selected = self.inactive.remove(position);
        std::mem::swap(active, &mut selected.value);
        selected.id = old_id;
        self.inactive.push(selected);
        self.active_id = Some(id);
        true
    }

    /// Closes a tab. Closing the final tab signals that the window should close.
    /// The caller exits the event loop on LastTab; the remaining active value is
    /// then dropped with KatzGui.
    pub(super) fn close(&mut self, id: TabId, active: &mut T) -> TabCloseResult<T> {
        let Some(index) = self.order.iter().position(|candidate| *candidate == id) else {
            return TabCloseResult::NotFound;
        };

        if self.active_id != Some(id) {
            let Some(position) = self.inactive.iter().position(|tab| tab.id == id) else {
                return TabCloseResult::NotFound;
            };

            self.order.remove(index);
            return TabCloseResult::Closed(self.inactive.remove(position).value);
        }

        if self.order.len() == 1 {
            self.order.clear();
            self.active_id = None;
            return TabCloseResult::LastTab;
        }

        let replacement_id = self.order[if index < self.order.len() - 1 {
            index + 1
        } else {
            index - 1
        }];

        let Some(position) = self
            .inactive
            .iter()
            .position(|tab| tab.id == replacement_id)
        else {
            return TabCloseResult::NotFound;
        };

        self.order.remove(index);
        let mut replacement = self.inactive.remove(position);
        std::mem::swap(active, &mut replacement.value);
        self.active_id = Some(replacement_id);
        TabCloseResult::Closed(replacement.value)
    }

    pub(super) fn active_id(&self) -> Option<TabId> {
        self.active_id
    }

    pub(super) fn inactive_value(&self, id: TabId) -> Option<&T> {
        self.inactive
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| &tab.value)
    }

    pub(super) fn active_index(&self) -> Option<usize> {
        let active_id = self.active_id?;
        self.order.iter().position(|id| *id == active_id)
    }

    pub(super) fn len(&self) -> usize {
        self.order.len()
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub(super) fn tab_ids(&self) -> &[TabId] {
        &self.order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_tab_is_active_and_background_tabs_keep_stable_ids() {
        let active = "first";
        let mut tabs = TabCollection::new();
        let first = tabs.active_id().unwrap();
        let second = tabs.insert_background("second").unwrap();

        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs.active_id(), Some(first));
        assert_eq!(active, "first");
        assert_eq!(tabs.tab_ids(), &[first, second]);
    }

    #[test]
    fn activation_swaps_complete_tab_values() {
        let mut active = "first";
        let mut tabs = TabCollection::new();
        let first = tabs.active_id().unwrap();
        let second = tabs.insert_background("second").unwrap();
        let third = tabs.insert_background("third").unwrap();

        assert!(tabs.activate(second, &mut active));
        assert_eq!(active, "second");
        assert_eq!(tabs.active_id(), Some(second));

        assert!(tabs.activate(third, &mut active));
        assert_eq!(active, "third");

        assert!(tabs.activate(first, &mut active));
        assert_eq!(active, "first");
    }

    #[test]
    fn activating_unknown_tab_does_not_change_selection() {
        let mut active = "first";
        let mut tabs = TabCollection::new();
        let first = tabs.active_id().unwrap();

        assert!(!tabs.activate(TabId(99), &mut active));
        assert_eq!(tabs.active_id(), Some(first));
        assert_eq!(active, "first");
    }

    #[test]
    fn closing_inactive_tab_preserves_active_tab() {
        let mut active = "first";
        let mut tabs = TabCollection::new();
        let first = tabs.active_id().unwrap();
        let second = tabs.insert_background("second").unwrap();

        match tabs.close(second, &mut active) {
            TabCloseResult::Closed(closed) => assert_eq!(closed, "second"),
            TabCloseResult::LastTab | TabCloseResult::NotFound => {
                panic!("unexpected close result")
            }
        }

        assert_eq!(tabs.active_id(), Some(first));
        assert_eq!(active, "first");
        assert_eq!(tabs.len(), 1);
    }

    #[test]
    fn closing_active_tab_selects_the_next_tab_or_previous_at_end() {
        let mut active = "first";
        let mut tabs = TabCollection::new();
        let first = tabs.active_id().unwrap();
        let second = tabs.insert_background("second").unwrap();
        let third = tabs.insert_background("third").unwrap();

        assert!(tabs.activate(second, &mut active));
        match tabs.close(second, &mut active) {
            TabCloseResult::Closed(closed) => assert_eq!(closed, "second"),
            TabCloseResult::LastTab | TabCloseResult::NotFound => {
                panic!("unexpected close result")
            }
        }
        assert_eq!(active, "third");
        assert_eq!(tabs.active_id(), Some(third));

        match tabs.close(third, &mut active) {
            TabCloseResult::Closed(closed) => assert_eq!(closed, "third"),
            TabCloseResult::LastTab | TabCloseResult::NotFound => {
                panic!("unexpected close result")
            }
        }
        assert_eq!(active, "first");
        assert_eq!(tabs.active_id(), Some(first));
    }

    #[test]
    fn closing_last_tab_marks_collection_empty() {
        let mut active = "only";
        let mut tabs = TabCollection::new();
        let only = tabs.active_id().unwrap();

        assert!(matches!(
            tabs.close(only, &mut active),
            TabCloseResult::LastTab
        ));
        assert!(tabs.is_empty());
        assert_eq!(tabs.active_id(), None);
        assert_eq!(tabs.active_index(), None);

        let replacement = tabs.insert_active("replacement", &mut active).unwrap();
        assert_eq!(active, "replacement");
        assert_eq!(tabs.active_id(), Some(replacement));
        assert_eq!(tabs.len(), 1);
    }

    #[test]
    fn insert_active_preserves_the_previous_tab() {
        let mut active = "first";
        let mut tabs = TabCollection::new();
        let first = tabs.active_id().unwrap();

        let second = tabs.insert_active("second", &mut active).unwrap();

        assert_eq!(active, "second");
        assert_eq!(tabs.active_id(), Some(second));
        assert_eq!(tabs.tab_ids(), &[first, second]);

        assert!(tabs.activate(first, &mut active));
        assert_eq!(active, "first");
    }
}
