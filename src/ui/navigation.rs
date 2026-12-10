use std::rc::Rc;

use crate::model::{QueryInput, SearchMode, SourceFilter};
use gtk4::{self as gtk, gdk, prelude::*};

const MODES: [(&str, &str, SearchMode); 5] = [
    ("All", "all:", SearchMode::All),
    ("Apps", "app:", SearchMode::Apps),
    ("Windows", "win:", SearchMode::Windows),
    ("Controls", "control:", SearchMode::Controls),
    ("Files", "file:", SearchMode::Files),
];

pub(crate) const ALL_MODES: &[(&str, &str)] = &[
    ("All", "all:"),
    ("Applications", "app:"),
    ("Windows", "win:"),
    ("Controls", "control:"),
    ("Files", "file:"),
    ("Passwords", "pass:"),
    ("Email", "mail:"),
    ("SSH", "ssh:"),
    ("Commands", "cmd:"),
    ("Web", "web:"),
    ("Calculator", "calc:"),
    ("Packages", "pkg:"),
    ("Keyboard shortcuts", "keys:"),
    ("Clipboard", "clip:"),
    ("Timers", "timer:"),
    ("Notifications", "notif:"),
    ("Wallpapers", "wall:"),
    ("Bookmarks", "bookmark:"),
    ("Recent Files", "recent:"),
];

pub(crate) fn select_prefix(entry: &gtk::Entry, default_mode: SearchMode, prefix: &str) {
    let text = QueryInput::parse(&entry.text(), default_mode).text;
    entry.set_text(&format!("{prefix} {text}"));
    entry.grab_focus();
    entry.set_position(-1);
}

#[derive(Clone)]
pub(crate) struct SearchNavigation {
    pub root: gtk::Box,
    buttons: Vec<gtk::ToggleButton>,
    picker: gtk::MenuButton,
    choices: Rc<Vec<ModeChoice>>,
}

struct ModeChoice {
    label: &'static str,
    prefix: &'static str,
    mode: SearchMode,
    source_filter: SourceFilter,
    button: gtk::ToggleButton,
}

impl SearchNavigation {
    pub fn new(entry: &gtk::Entry, default_mode: SearchMode) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        root.add_css_class("launcher-navigation");
        let mut buttons = Vec::<gtk::ToggleButton>::new();
        for (index, (label, _, mode)) in MODES.iter().enumerate() {
            let button = gtk::ToggleButton::with_label(label);
            button.add_css_class("launcher-mode");
            button.set_focus_on_click(false);
            button.set_tooltip_text(Some(&format!("{label} · Ctrl+{}", index + 1)));
            if let Some(first) = buttons.first() {
                button.set_group(Some(first));
            }
            let entry_for_click = entry.downgrade();
            let mode = *mode;
            button.connect_clicked(move |_| {
                let Some(entry_for_click) = entry_for_click.upgrade() else {
                    return;
                };
                let query = query_for_mode(&entry_for_click.text(), default_mode, mode);
                entry_for_click.grab_focus();
                entry_for_click.set_text(&query);
                entry_for_click.set_position(-1);
                entry_for_click.select_region(-1, -1);
            });
            root.append(&button);
            buttons.push(button);
        }
        let picker = gtk::MenuButton::builder()
            .label("More")
            .tooltip_text("Search all modes · Ctrl+K")
            .build();
        if let Some(button) = picker.first_child() {
            button.add_css_class("launcher-mode");
        }
        let popover = gtk::Popover::new();
        popover.set_has_arrow(false);
        popover.add_css_class("launcher-mode-popover");
        let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let filter = gtk::SearchEntry::builder()
            .placeholder_text("Find a mode…")
            .build();
        content.append(&filter);
        let choices = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let mut mode_buttons = Vec::new();
        for &(label, prefix) in ALL_MODES {
            let button = gtk::ToggleButton::new();
            button.add_css_class("launcher-mode-choice");
            button.update_property(&[gtk::accessible::Property::Label(label)]);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            let check = gtk::Image::from_icon_name("object-select-symbolic");
            check.add_css_class("launcher-mode-check");
            let name = gtk::Label::new(Some(label));
            name.set_xalign(0.0);
            name.set_hexpand(true);
            let shortcut = gtk::Label::new(Some(prefix));
            shortcut.add_css_class("launcher-mode-prefix");
            row.append(&check);
            row.append(&name);
            row.append(&shortcut);
            button.set_child(Some(&row));
            let entry = entry.downgrade();
            let popover = popover.downgrade();
            button.connect_clicked(move |_| {
                let (Some(entry), Some(popover)) = (entry.upgrade(), popover.upgrade()) else {
                    return;
                };
                popover.popdown();
                select_prefix(&entry, default_mode, prefix);
            });
            choices.append(&button);
            let query = QueryInput::parse(prefix, SearchMode::All);
            mode_buttons.push(ModeChoice {
                label,
                prefix,
                mode: query.mode,
                source_filter: query.source_filter,
                button,
            });
        }
        let empty = gtk::Label::new(Some("No matching modes"));
        empty.add_css_class("launcher-mode-empty");
        empty.set_visible(false);
        choices.append(&empty);
        let mode_buttons = Rc::new(mode_buttons);
        let filtered_buttons = mode_buttons.clone();
        filter.connect_changed(move |filter| {
            let text = filter.text().trim().to_lowercase();
            let mut found = false;
            for choice in filtered_buttons.iter() {
                let matches =
                    choice.label.to_lowercase().contains(&text) || choice.prefix.contains(&text);
                choice.button.set_visible(matches);
                found |= matches;
            }
            empty.set_visible(!found);
        });
        let keys = gtk::EventControllerKey::new();
        let key_buttons = mode_buttons.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Down {
                if let Some(choice) = key_buttons.iter().find(|choice| choice.button.is_visible()) {
                    choice.button.grab_focus();
                }
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        });
        filter.add_controller(keys);
        let enter_buttons = mode_buttons.clone();
        filter.connect_activate(move |_| {
            if let Some(choice) = enter_buttons
                .iter()
                .find(|choice| choice.button.is_visible())
            {
                choice.button.emit_clicked();
            }
        });
        let scroll = gtk::ScrolledWindow::builder()
            .min_content_width(280)
            .max_content_height(360)
            .propagate_natural_height(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&choices)
            .build();
        content.append(&scroll);
        popover.set_child(Some(&content));
        let dismiss = gtk::EventControllerKey::new();
        dismiss.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_popover = popover.downgrade();
        dismiss.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(popover) = weak_popover.upgrade()
            {
                popover.popdown();
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        });
        popover.add_controller(dismiss);
        popover.connect_show(move |_| {
            filter.set_text("");
            filter.grab_focus();
        });
        let entry_for_close = entry.downgrade();
        popover.connect_closed(move |_| {
            let Some(entry) = entry_for_close.upgrade() else {
                return;
            };
            let Some(window) = entry.root().and_downcast::<gtk::ApplicationWindow>() else {
                return;
            };
            // GtkMenuButton restores focus to its toggle as the popover closes.
            gtk::glib::idle_add_local_once(move || {
                if entry.is_mapped() {
                    entry.grab_focus_without_selecting();
                }
            });
            gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(50), move || {
                if window.is_visible() && !window.is_active() {
                    window.close();
                }
            });
        });
        picker.set_popover(Some(&popover));
        root.append(&picker);
        let navigation = Self {
            root,
            buttons,
            picker,
            choices: mode_buttons,
        };
        navigation.update(entry, default_mode);
        let navigation_for_query = navigation.clone();
        entry.connect_changed(move |entry| navigation_for_query.update(entry, default_mode));
        navigation
    }

    fn update(&self, entry: &gtk::Entry, default_mode: SearchMode) {
        let query = QueryInput::parse(&entry.text(), default_mode);
        let mut primary = false;
        for (button, (_, _, candidate)) in self.buttons.iter().zip(MODES) {
            let active = candidate == query.mode && query.source_filter == SourceFilter::All;
            button.set_active(active);
            primary |= active;
        }
        let mut picker_label = "More";
        for choice in self.choices.iter() {
            let active = (choice.mode, choice.source_filter) == (query.mode, query.source_filter);
            choice.button.set_active(active);
            if active && !primary {
                picker_label = choice.label;
            }
        }
        if self.picker.label().as_deref() != Some(picker_label) {
            self.picker.set_label(picker_label);
        }
        if primary {
            self.picker.remove_css_class("current-mode");
        } else {
            self.picker.add_css_class("current-mode");
        }
    }

    pub fn picker_visible(&self) -> bool {
        self.picker
            .popover()
            .is_some_and(|popover| popover.is_visible())
    }

    pub fn activate_shortcut(&self, key: gdk::Key, modifiers: gdk::ModifierType) -> bool {
        if !self.root.is_sensitive() || !modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
            return false;
        }
        if key == gdk::Key::k {
            self.picker.popup();
            return true;
        }
        let index = match key {
            gdk::Key::_1 => 0,
            gdk::Key::_2 => 1,
            gdk::Key::_3 => 2,
            gdk::Key::_4 => 3,
            gdk::Key::_5 => 4,
            _ => return false,
        };
        self.buttons[index].emit_clicked();
        true
    }
}

fn query_for_mode(raw: &str, default_mode: SearchMode, target: SearchMode) -> String {
    let query = QueryInput::parse(raw, default_mode);
    let prefix = MODES.iter().find(|(_, _, mode)| *mode == target).unwrap().1;
    if target == SearchMode::All && default_mode == SearchMode::All {
        query.text
    } else {
        format!("{prefix} {}", query.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_discoverable_mode_has_a_working_prefix() {
        for &(label, prefix) in ALL_MODES {
            let query = QueryInput::parse(&format!("{prefix} example"), SearchMode::All);
            assert_eq!(query.text, "example", "{label} prefix must be recognized");
            if label != "All" && label != "Bookmarks" && label != "Recent Files" {
                assert_ne!(query.mode, SearchMode::All, "{label} must narrow the mode");
            }
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn bookmarks_and_recents_select_the_picker_and_keep_the_query() {
        gtk::init().unwrap();
        let entry = gtk::Entry::new();
        let navigation = SearchNavigation::new(&entry, SearchMode::Apps);
        for (prefix, label) in [("bookmark:", "Bookmarks"), ("recent:", "Recent Files")] {
            let query = format!("{prefix} project notes");
            entry.set_text(&query);
            assert_eq!(entry.text(), query);
            assert_eq!(navigation.picker.label().as_deref(), Some(label));
            assert!(navigation.buttons.iter().all(|button| !button.is_active()));
            let selected: Vec<_> = navigation
                .choices
                .iter()
                .filter(|choice| choice.button.is_active())
                .map(|choice| choice.label)
                .collect();
            assert_eq!(selected, [label]);
        }
        navigation.buttons[1].emit_clicked();
        assert_eq!(entry.text(), "app: project notes");
        assert!(navigation.buttons[1].is_active());
        assert_eq!(navigation.picker.label().as_deref(), Some("More"));
    }

    #[test]
    fn switching_scope_preserves_search_text_and_replaces_the_prefix() {
        assert_eq!(
            query_for_mode("win: firefox", SearchMode::All, SearchMode::Apps),
            "app: firefox"
        );
        assert_eq!(
            query_for_mode("file: project notes", SearchMode::All, SearchMode::All),
            "project notes"
        );
    }

    #[test]
    fn all_can_escape_a_dedicated_launch_mode() {
        let query = query_for_mode("firefox", SearchMode::Windows, SearchMode::All);
        assert_eq!(
            QueryInput::parse(&query, SearchMode::Windows).mode,
            SearchMode::All
        );
        assert_eq!(
            QueryInput::parse(&query, SearchMode::Windows).text,
            "firefox"
        );
    }
}
