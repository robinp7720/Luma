mod actions;
mod cockpit;
mod config;
mod mail_eds_protocol;
mod model;
mod password;
mod persistence;
mod prediction;
mod search_runtime;
mod settings;
mod sources;
mod ui;

use crate::actions::{
    copy_pass_entry, execute_desktop_control_operation, execute_password_operation,
    execute_power_operation, inspected_password_results, load_pass_credential,
    password_field_action_results, password_field_results, power_confirmation_results,
    power_requires_confirmation,
};
use crate::cockpit::{CockpitClient, ContextSnapshot, DesktopContext, merge_context_results};
use crate::config::{ConfigStore, EmailBackendPreference, EmailConfig};
use crate::model::{Action, PackageManager, QueryInput, ResultItem, SearchMode};
use crate::model::{PasswordOperation, VigilCommand, WindowFocusTarget};
use crate::password::{
    Credential, format_generated_pass_entry, generate_password, parse_credential,
    pass_insert_command, run_program_input,
};
use crate::settings::open_config_panel;
use crate::sources::{
    SearchSnapshot, Sources, append_deferred_results, evolution_helper_command, focus_window,
    focused_window_target, no_results_item, run_mail_helper_action,
};
use crate::ui::navigation::SearchNavigation;
use crate::ui::results::{
    background_processing_after_update, clear_level_controls, finalize_loaded_results,
    install_frame_profiler, move_selection, nudge_level, pending_deferred_results,
    profiling_enabled, rebuild_results, same_presentation, set_background_processing,
    set_level_sink, sync_levels,
};
use crate::ui::theme::apply_css;
use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use gtk4::gdk;
use gtk4::gdk::prelude::*;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, Entry, EventControllerKey, Image,
    Label, ListBox, Orientation, Overlay, ScrolledWindow, SelectionMode, Spinner,
};
use gtk4_layer_shell::LayerShell;
use std::cell::{Cell, RefCell};
use std::process::Command;
use std::rc::Rc;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::Duration;

static APP_CONFIG: OnceLock<Arc<ConfigStore>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum LauncherPlacement {
    #[default]
    Center,
    /// Under the bar's status area on the right, next to quick settings.
    Bar,
    /// Under the bar's search button on the left.
    BarStart,
}

#[derive(Parser, Clone, Debug)]
#[command(name = "Luma")]
#[command(
    about = "Unified predictive desktop launcher for apps, windows, files, passwords, email, SSH, commands, web, and libqalculate"
)]
struct Cli {
    /// Prepare the launcher without opening a window and keep it available.
    #[arg(long, exclusive = true)]
    background: bool,
    /// Close an already visible launcher when the same shortcut is repeated.
    #[arg(long)]
    toggle: bool,
    #[arg(long, value_enum)]
    mode: Option<SearchMode>,

    #[arg(long)]
    query: Option<String>,

    #[arg(long, value_enum)]
    context: Option<DesktopContext>,

    #[arg(long)]
    output: Option<String>,

    #[arg(long, value_enum, default_value_t)]
    placement: LauncherPlacement,
}

#[cfg(test)]
const LAUNCHER_SURFACE_MARGIN_PX: i32 = 56;
const LAUNCHER_SHADOW_Y_OFFSET_PX: i32 = 18;
const LAUNCHER_SHADOW_BLUR_PX: i32 = 44;
const LAUNCHER_SURFACE_MARGIN_BOTTOM_PX: i32 =
    LAUNCHER_SHADOW_BLUR_PX + LAUNCHER_SHADOW_Y_OFFSET_PX + 8;
#[derive(Clone, Debug)]
struct AddPasswordDraft {
    entry: String,
    username: Option<String>,
    url: Option<String>,
    step: AddPasswordStep,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AddPasswordStep {
    Username,
    Url,
}

const DEFERRED_SEARCH_IDLE_DELAY_MS: u64 = 180;
const SOURCE_CACHE_LIFETIME: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct SearchController {
    window: ApplicationWindow,
    entry: Entry,
    spinner: Spinner,
    sources: Arc<Sources>,
    list: ListBox,
    scroller: ScrolledWindow,
    current_results: Rc<RefCell<Vec<ResultItem>>>,
    clipboard_url: Rc<RefCell<Option<String>>>,
    add_password_draft: Rc<RefCell<Option<AddPasswordDraft>>>,
    mode: SearchMode,
    cockpit_context: Option<DesktopContext>,
    cockpit_output: Option<String>,
    cockpit_contexts: Rc<RefCell<Vec<ContextSnapshot>>>,
    cockpit_available: Rc<Cell<bool>>,
    cockpit_header: ContextHeader,
    cockpit_update_tx: std::sync::mpsc::Sender<Result<Vec<ContextSnapshot>, String>>,
    cockpit_update_rx: Rc<RefCell<std::sync::mpsc::Receiver<Result<Vec<ContextSnapshot>, String>>>>,
    cockpit_command_tx: std::sync::mpsc::Sender<CockpitCommandResult>,
    cockpit_command_rx: Rc<RefCell<std::sync::mpsc::Receiver<CockpitCommandResult>>>,
    cockpit_refresh_in_flight: Arc<AtomicBool>,
    state: Rc<RefCell<SearchAsyncState>>,
    source_counts: GtkBox,
    wallpaper_controls: ui::wallpapers::WallpaperControls,
    wallpaper_busy: Rc<Cell<bool>>,
    workers: Vec<search_runtime::LatestWorker>,
    cancel: Rc<RefCell<Arc<AtomicBool>>>,
    update_tx: std::sync::mpsc::Sender<SearchUpdate>,
    update_rx: Rc<RefCell<std::sync::mpsc::Receiver<SearchUpdate>>>,
}

#[derive(Clone)]
struct ContextHeader {
    root: GtkBox,
    icon: Image,
    title: Label,
    summary: Label,
    detail: Label,
    health: Label,
    open_button: Button,
}

enum CockpitCommandResult {
    Action(std::result::Result<(), String>),
    Open(std::result::Result<(), String>),
}

#[derive(Debug, Default)]
struct SearchAsyncState {
    generation: u64,
    pending_timeout: Option<glib::SourceId>,
    presentation: ResultsPresentation,
    local_results: Option<(QueryInput, Vec<ResultItem>)>,
    deferred_results: Vec<ResultItem>,
    providers_pending: usize,
    activate_when_ready: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ResultsPresentation {
    #[default]
    Search,
    Submenu,
}

fn accepts_search_update(state: &SearchAsyncState, generation: u64) -> bool {
    state.generation == generation && state.presentation == ResultsPresentation::Search
}

fn search_results_pending(state: &SearchAsyncState, has_results: bool, loading: bool) -> bool {
    state.presentation == ResultsPresentation::Search
        && (state.local_results.is_none() || (!has_results && loading))
}

fn accepts_automatic_refresh(state: &SearchAsyncState) -> bool {
    state.presentation == ResultsPresentation::Search
}

#[derive(Debug)]
struct SearchUpdate {
    generation: u64,
    phase: SearchUpdatePhase,
    snapshot: SearchSnapshot,
    deferred_results: Vec<ResultItem>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchUpdatePhase {
    Immediate,
    Deferred,
}

impl SearchController {
    fn new(
        window: ApplicationWindow,
        entry: Entry,
        spinner: Spinner,
        sources: Arc<Sources>,
        list: ListBox,
        scroller: ScrolledWindow,
        current_results: Rc<RefCell<Vec<ResultItem>>>,
        clipboard_url: Rc<RefCell<Option<String>>>,
        add_password_draft: Rc<RefCell<Option<AddPasswordDraft>>>,
        mode: SearchMode,
        cockpit_context: Option<DesktopContext>,
        cockpit_output: Option<String>,
        cockpit_header: ContextHeader,
        wallpaper_controls: ui::wallpapers::WallpaperControls,
    ) -> Self {
        let (update_tx, update_rx) = std::sync::mpsc::channel();
        let (cockpit_update_tx, cockpit_update_rx) = std::sync::mpsc::channel();
        let (cockpit_command_tx, cockpit_command_rx) = std::sync::mpsc::channel();
        Self {
            wallpaper_controls,
            wallpaper_busy: Rc::new(Cell::new(false)),
            window,
            entry,
            spinner,
            sources,
            list,
            scroller,
            current_results,
            clipboard_url,
            add_password_draft,
            mode,
            cockpit_context,
            cockpit_output,
            cockpit_contexts: Rc::new(RefCell::new(Vec::new())),
            cockpit_available: Rc::new(Cell::new(false)),
            cockpit_header,
            cockpit_update_tx,
            cockpit_update_rx: Rc::new(RefCell::new(cockpit_update_rx)),
            cockpit_command_tx,
            cockpit_command_rx: Rc::new(RefCell::new(cockpit_command_rx)),
            cockpit_refresh_in_flight: Arc::new(AtomicBool::new(false)),
            state: Rc::new(RefCell::new(SearchAsyncState::default())),
            source_counts: GtkBox::new(Orientation::Horizontal, 4),
            workers: (0..8)
                .map(|_| search_runtime::LatestWorker::new())
                .collect(),
            cancel: Rc::new(RefCell::new(Arc::new(AtomicBool::new(false)))),
            update_tx,
            update_rx: Rc::new(RefCell::new(update_rx)),
        }
    }

    fn start_update_poller(&self) {
        let controller = self.clone();
        glib::timeout_add_local(Duration::from_millis(16), move || {
            if !controller.window.is_visible() {
                return glib::ControlFlow::Break;
            }
            controller.drain_updates();
            controller.drain_cockpit_updates();
            glib::ControlFlow::Continue
        });

        let controller = self.clone();
        glib::timeout_add_local(Duration::from_millis(750), move || {
            if !controller.window.is_visible() {
                return glib::ControlFlow::Break;
            }
            controller.request_cockpit_refresh();
            glib::ControlFlow::Continue
        });
        self.request_cockpit_refresh();
    }

    fn refresh(&self) {
        if self.wallpaper_busy.get() || self.add_password_draft.borrow().is_some() {
            return;
        }

        self.state.borrow_mut().presentation = ResultsPresentation::Search;
        let query = self.entry.text().to_string();
        self.wallpaper_controls
            .root
            .set_visible(QueryInput::parse(&query, self.mode).mode == SearchMode::Wallpapers);
        let clipboard_url = self.clipboard_url.borrow().clone();
        let generation = self.bump_generation();

        let sources = self.sources.clone();
        let mode = if self.cockpit_context.is_some() && !query.trim().is_empty() {
            SearchMode::All
        } else {
            self.mode
        };
        set_background_processing(&self.spinner, true);
        let tx = self.update_tx.clone();
        self.workers[0].submit(self.cancel.borrow().clone(), move || {
            let snapshot = sources.search_snapshot(&query, mode, clipboard_url.as_deref());
            let _ = tx.send(SearchUpdate {
                generation,
                phase: SearchUpdatePhase::Immediate,
                snapshot,
                deferred_results: Vec::new(),
            });
        });
    }

    fn drain_updates(&self) {
        loop {
            let update = { self.update_rx.borrow_mut().try_recv() };

            match update {
                Ok(update) => self.apply_search_update(update),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }
    }

    fn bump_generation(&self) -> u64 {
        let mut state = self.state.borrow_mut();
        state.generation = state.generation.saturating_add(1);
        state.local_results = None;
        state.deferred_results.clear();
        state.providers_pending = 0;
        state.activate_when_ready = false;
        self.cancel
            .borrow()
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.cancel.replace(Arc::new(AtomicBool::new(false)));
        if let Some(source) = state.pending_timeout.take() {
            source.remove();
        }
        state.generation
    }

    fn refresh_if_searching(&self) {
        // Let a slower provider finish; periodic desktop updates must not keep
        // invalidating its generation before any results can become visible.
        if accepts_automatic_refresh(&self.state.borrow()) && !self.spinner.is_visible() {
            self.refresh();
        }
    }

    fn pause_search_updates(&self) {
        self.source_counts.set_visible(false);
        let mut state = self.state.borrow_mut();
        state.generation = state.generation.saturating_add(1);
        state.local_results = None;
        state.deferred_results.clear();
        state.providers_pending = 0;
        state.activate_when_ready = false;
        self.cancel
            .borrow()
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.cancel.replace(Arc::new(AtomicBool::new(false)));
        if let Some(source) = state.pending_timeout.take() {
            source.remove();
        }
        state.presentation = ResultsPresentation::Submenu;
        set_background_processing(&self.spinner, false);
    }

    fn show_submenu_results(&self, results: Vec<ResultItem>) {
        self.pause_search_updates();
        rebuild_results(&self.list, &self.scroller, &results, None);
        self.current_results.replace(results);
    }

    fn show_submenu_status(&self, item: ResultItem) {
        self.show_submenu_results(vec![item]);
    }

    fn schedule_deferred(&self, snapshot: SearchSnapshot, generation: u64) {
        let controller = self.clone();
        let snapshot_for_timeout = snapshot.clone();
        let source_id = glib::timeout_add_local_once(
            Duration::from_millis(DEFERRED_SEARCH_IDLE_DELAY_MS),
            move || {
                if controller.state.borrow().generation != generation {
                    return;
                }

                controller.state.borrow_mut().pending_timeout = None;

                let sources = controller.sources.clone();
                let snapshot = snapshot_for_timeout.clone();
                let tx = controller.update_tx.clone();
                let integrated_controls = controller.cockpit_available.get();
                let plans = snapshot.deferred.providers();
                controller.state.borrow_mut().providers_pending = plans.len();
                for (index, plan) in plans.into_iter().enumerate() {
                    let sources = sources.clone();
                    let tx = tx.clone();
                    let mut snapshot = snapshot.clone();
                    snapshot.deferred = plan;
                    controller.workers[index + 1].submit(
                        controller.cancel.borrow().clone(),
                        move || {
                            let started = std::time::Instant::now();
                            let deferred_results = sources.search_deferred_results_with_desktop(
                                &snapshot,
                                integrated_controls,
                            );
                            if profiling_enabled() {
                                eprintln!(
                                    "[luma-profile] provider={:?} duration={:.2}ms cancelled={}",
                                    snapshot.deferred,
                                    started.elapsed().as_secs_f64() * 1000.0,
                                    search_runtime::cancelled()
                                );
                            }
                            if !search_runtime::cancelled() {
                                let _ = tx.send(SearchUpdate {
                                    generation,
                                    phase: SearchUpdatePhase::Deferred,
                                    snapshot,
                                    deferred_results,
                                });
                            }
                        },
                    );
                }
            },
        );
        self.state.borrow_mut().pending_timeout = Some(source_id);
    }

    fn apply_search_update(&self, update: SearchUpdate) {
        let SearchUpdate {
            generation,
            phase,
            snapshot,
            deferred_results,
        } = update;

        if !accepts_search_update(&self.state.borrow(), generation) {
            return;
        }

        set_background_processing(
            &self.spinner,
            background_processing_after_update(phase, !snapshot.deferred.is_empty()),
        );

        if phase == SearchUpdatePhase::Immediate {
            self.wallpaper_controls
                .sync(&self.sources.wallpaper_session);
            self.state.borrow_mut().local_results =
                Some((snapshot.query.clone(), snapshot.immediate_results.clone()));
            let results =
                self.integrate_cockpit_results(snapshot.immediate_results.clone(), &snapshot.query);
            if snapshot.deferred.is_empty() {
                let results = finalize_loaded_results(results, &snapshot.query);
                self.render_results(results);
            } else {
                let results = pending_deferred_results(results);
                self.render_results(results);
                self.schedule_deferred(snapshot, generation);
            }
            self.activate_pending();
            return;
        }

        let deferred_results = {
            let mut state = self.state.borrow_mut();
            state.providers_pending = state.providers_pending.saturating_sub(1);
            state.deferred_results.extend(deferred_results);
            set_background_processing(&self.spinner, state.providers_pending > 0);
            state.deferred_results.clone()
        };
        let results = append_deferred_results(snapshot.immediate_results.clone(), deferred_results);
        self.state.borrow_mut().local_results = Some((snapshot.query.clone(), results.clone()));
        let mut results = self.integrate_cockpit_results(results, &snapshot.query);
        if results.is_empty() && self.state.borrow().providers_pending == 0 {
            results.push(no_results_item(&snapshot.query));
        }
        self.render_results(results);
        self.activate_pending();
    }

    fn activate_pending(&self) {
        let ready = !self.current_results.borrow().is_empty() || !self.spinner.is_visible();
        let activate = {
            let mut state = self.state.borrow_mut();
            let activate = state.activate_when_ready && ready;
            if activate {
                state.activate_when_ready = false;
            }
            activate
        };
        if activate {
            self.entry.emit_activate();
        }
    }

    fn integrate_cockpit_results(
        &self,
        results: Vec<ResultItem>,
        query: &QueryInput,
    ) -> Vec<ResultItem> {
        if !matches!(query.mode, SearchMode::All | SearchMode::Controls)
            || (self.cockpit_context.is_none()
                && query.mode == SearchMode::All
                && query.text.trim().is_empty())
        {
            return results;
        }
        merge_context_results(
            results,
            &self.cockpit_contexts.borrow(),
            self.cockpit_context,
            &query.text,
            self.cockpit_available.get(),
        )
    }

    fn request_cockpit_refresh(&self) {
        if self.cockpit_refresh_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let tx = self.cockpit_update_tx.clone();
        let in_flight = self.cockpit_refresh_in_flight.clone();
        thread::spawn(move || {
            let result = CockpitClient::from_env()
                .and_then(|client| client.contexts(None))
                .map_err(|error| error.to_string());
            let _ = tx.send(result);
            in_flight.store(false, Ordering::Release);
        });
    }

    fn drain_cockpit_updates(&self) {
        let mut changed = false;
        let mut lost_desktop = false;
        loop {
            match self.cockpit_update_rx.borrow_mut().try_recv() {
                Ok(Ok(contexts)) => {
                    changed |= !self.cockpit_available.replace(true)
                        || *self.cockpit_contexts.borrow() != contexts;
                    self.cockpit_contexts.replace(contexts);
                }
                Ok(Err(_)) => {
                    let was_available = self.cockpit_available.replace(false);
                    changed |= was_available;
                    lost_desktop |= was_available;
                    self.cockpit_contexts.borrow_mut().clear();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if changed {
            self.update_context_header();
            if lost_desktop && accepts_automatic_refresh(&self.state.borrow()) {
                self.refresh();
            }
            // Desktop telemetry updates the presentation only. Re-running the
            // whole search every 750 ms spawns tools and disrupts selection.
            let state = self.state.borrow();
            if accepts_automatic_refresh(&state)
                && let Some((query, local)) = &state.local_results
            {
                let results = self.integrate_cockpit_results(local.clone(), query);
                let results = if self.spinner.is_visible() {
                    pending_deferred_results(results)
                } else {
                    finalize_loaded_results(results, query)
                };
                self.render_results(results);
            }
        }

        loop {
            match self.cockpit_command_rx.borrow_mut().try_recv() {
                Ok(CockpitCommandResult::Action(Ok(()))) => {
                    self.request_cockpit_refresh();
                }
                Ok(CockpitCommandResult::Open(Ok(()))) => {
                    self.window.close();
                }
                Ok(CockpitCommandResult::Action(Err(message)))
                | Ok(CockpitCommandResult::Open(Err(message))) => {
                    show_status_result(
                        &self.list,
                        &self.scroller,
                        &self.current_results,
                        action_failure_result(&message),
                    );
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }
    }

    fn update_context_header(&self) {
        if let Some(selected) = self.cockpit_context {
            let contexts = self.cockpit_contexts.borrow();
            self.cockpit_header
                .update(contexts.iter().find(|context| context.context == selected));
        }
    }

    fn execute_cockpit_action(&self, action: crate::cockpit::ContextAction) {
        show_status_result(
            &self.list,
            &self.scroller,
            &self.current_results,
            ResultItem {
                title: "Applying control…".to_string(),
                subtitle: "Waiting for Vigil".to_string(),
                source: "Vigil",
                icon_name: "emblem-synchronizing-symbolic".to_string(),
                ..Default::default()
            },
        );
        let tx = self.cockpit_command_tx.clone();
        thread::spawn(move || {
            let result = CockpitClient::from_env()
                .and_then(|client| client.execute(action))
                .map_err(|error| error.to_string());
            let _ = tx.send(CockpitCommandResult::Action(result));
        });
    }

    /// Level sliders stream values to Vigil through one worker, which drops
    /// stale values so a fast drag never queues up behind the socket.
    fn install_level_sink(&self) {
        let (level_tx, level_rx) = std::sync::mpsc::channel::<crate::cockpit::ContextAction>();
        let error_tx = self.cockpit_command_tx.clone();
        thread::spawn(move || {
            while let Ok(mut action) = level_rx.recv() {
                while let Ok(newer) = level_rx.try_recv() {
                    action = newer;
                }
                let result = CockpitClient::from_env().and_then(|client| client.execute(action));
                if let Err(error) = result {
                    let _ = error_tx.send(CockpitCommandResult::Action(Err(error.to_string())));
                }
            }
        });
        set_level_sink(Rc::new(move |action, percent| {
            if let Action::CockpitControl { action } = action
                && let Some(action) = action.with_level(percent)
            {
                let _ = level_tx.send(action);
            }
        }));
    }

    fn open_cockpit_context(&self, context: DesktopContext) {
        let tx = self.cockpit_command_tx.clone();
        let output = self.cockpit_output.clone();
        thread::spawn(move || {
            let result = CockpitClient::from_env()
                .and_then(|client| client.open_context(context, output))
                .map_err(|error| error.to_string());
            let _ = tx.send(CockpitCommandResult::Open(result));
        });
    }

    fn render_results(&self, results: Vec<ResultItem>) {
        let count_sources = |items: &[ResultItem]| {
            let mut counts = std::collections::BTreeMap::new();
            for item in items {
                if let Some(&(_, prefix)) = ui::navigation::ALL_MODES
                    .iter()
                    .find(|(label, _)| *label == item.source)
                {
                    *counts.entry((item.source, prefix)).or_insert(0usize) += 1;
                }
            }
            counts
        };
        let counts = count_sources(&results);
        let can_narrow = counts.len() > 1;
        if can_narrow
            && (!self.source_counts.is_visible()
                || counts != count_sources(&self.current_results.borrow()))
        {
            while let Some(child) = self.source_counts.first_child() {
                self.source_counts.remove(&child);
            }
            for ((source, prefix), count) in counts {
                let button = Button::with_label(&format!("{source} {count}"));
                button.add_css_class("launcher-mode");
                button.add_css_class("launcher-source-filter");
                button.set_tooltip_text(Some(&format!("Search only {source}")));
                let (entry, mode) = (self.entry.clone(), self.mode);
                button
                    .connect_clicked(move |_| ui::navigation::select_prefix(&entry, mode, prefix));
                self.source_counts.append(&button);
            }
        }
        self.source_counts.set_visible(can_narrow);
        if same_presentation(&self.current_results.borrow(), &results) {
            sync_levels(&results);
            self.current_results.replace(results);
            return;
        }
        // Keep the user's arrow-key selection anchored to its item when a rebuild
        // is triggered by deferred results arriving, rather than snapping to row 0.
        let previous_selection = self
            .list
            .selected_row()
            .map(|row| row.index())
            .filter(|index| *index >= 0)
            .and_then(|index| self.current_results.borrow().get(index as usize).cloned());
        self.current_results.replace(results.clone());
        rebuild_results(
            &self.list,
            &self.scroller,
            &results,
            previous_selection.as_ref(),
        );
        self.current_results.replace(results);
    }
}

impl ContextHeader {
    fn new(context: Option<DesktopContext>) -> Self {
        let root = GtkBox::new(Orientation::Horizontal, 12);
        root.add_css_class("launcher-context");
        root.set_visible(context.is_some());

        let icon = Image::from_icon_name("preferences-system-symbolic");
        icon.set_pixel_size(24);
        icon.add_css_class("launcher-context-icon");

        let text = GtkBox::new(Orientation::Vertical, 2);
        text.set_hexpand(true);
        let title = Label::new(Some(context.map(DesktopContext::as_str).unwrap_or("Vigil")));
        title.add_css_class("launcher-context-title");
        title.set_xalign(0.0);
        let summary = Label::new(Some("Connecting to Vigil…"));
        summary.add_css_class("launcher-context-summary");
        summary.set_xalign(0.0);
        let detail = Label::new(Some("Live desktop state"));
        detail.add_css_class("launcher-context-detail");
        detail.set_xalign(0.0);
        text.append(&title);
        text.append(&summary);
        text.append(&detail);

        let health = Label::new(Some("Connecting"));
        health.add_css_class("launcher-context-health");
        health.set_valign(Align::Center);
        let open_button = Button::from_icon_name("go-next-symbolic");
        open_button.add_css_class("launcher-context-open");
        open_button.set_tooltip_text(Some("Open detailed quick settings"));

        root.append(&icon);
        root.append(&text);
        root.append(&health);
        root.append(&open_button);
        Self {
            root,
            icon,
            title,
            summary,
            detail,
            health,
            open_button,
        }
    }

    fn update(&self, context: Option<&ContextSnapshot>) {
        for class in ["is-healthy", "is-degraded", "is-unavailable"] {
            self.root.remove_css_class(class);
        }
        if let Some(context) = context {
            self.open_button.set_sensitive(true);
            self.icon.set_icon_name(Some(&context.icon_name));
            self.title.set_label(&context.title);
            self.summary.set_label(&context.summary);
            self.detail.set_label(&context.detail);
            let (label, class) = match context.health {
                crate::cockpit::ContextHealth::Healthy => ("Live", "is-healthy"),
                crate::cockpit::ContextHealth::Degraded => ("Stale", "is-degraded"),
                crate::cockpit::ContextHealth::Unavailable => ("Unavailable", "is-unavailable"),
            };
            self.health.set_label(label);
            self.root.add_css_class(class);
        } else {
            self.open_button.set_sensitive(false);
            self.icon.set_icon_name(Some("network-offline-symbolic"));
            self.summary.set_label("Vigil unavailable");
            self.detail.set_label("Using Luma's local desktop controls");
            self.health.set_label("Offline");
            self.root.add_css_class("is-unavailable");
        }
    }
}

fn activate_cockpit_item(search: &SearchController, item: &ResultItem) -> bool {
    // Sliders apply as they move; Enter has nothing left to do.
    if item.level.is_some() {
        return true;
    }
    match &item.action {
        Action::CockpitControl { action } => {
            search.execute_cockpit_action(action.clone());
            true
        }
        Action::OpenCockpitContext { context } => {
            search.open_cockpit_context(*context);
            true
        }
        _ => false,
    }
}

fn monitor_for_connector(connector: &str) -> Option<gdk::Monitor> {
    let display = gdk::Display::default()?;
    let monitors = display.monitors();
    (0..monitors.n_items())
        .filter_map(|index| monitors.item(index))
        .filter_map(|item| item.downcast::<gdk::Monitor>().ok())
        .find(|monitor| monitor.connector().as_deref() == Some(connector))
}

fn layer_shell_enabled(display_is_wayland: bool, protocol_supported: bool) -> bool {
    display_is_wayland && protocol_supported
}

fn layer_shell_supported() -> bool {
    let display_is_wayland =
        gdk::Display::default().is_some_and(|display| display.backend().is_wayland());
    if !display_is_wayland {
        return false;
    }

    layer_shell_enabled(display_is_wayland, gtk4_layer_shell::is_supported())
}

pub(crate) fn app_config() -> Option<Arc<ConfigStore>> {
    APP_CONFIG.get().cloned()
}

fn main() -> glib::ExitCode {
    let started = std::time::Instant::now();
    let args: Vec<String> = std::env::args().collect();
    configure_gdk_backend();
    let application = Application::builder()
        .application_id("me.robindecker.Luma")
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    application.add_main_option(
        "background",
        glib::Char::from(b'\0'),
        glib::OptionFlags::NONE,
        glib::OptionArg::None,
        "Prepare the launcher in the background for this desktop session",
        None,
    );
    application.add_main_option(
        "toggle",
        glib::Char::from(b'\0'),
        glib::OptionFlags::NONE,
        glib::OptionArg::None,
        "Toggle the requested launcher",
        None,
    );
    application.add_main_option(
        "mode",
        glib::Char::from(b'\0'),
        glib::OptionFlags::NONE,
        glib::OptionArg::String,
        "Launcher mode",
        Some("MODE"),
    );
    application.add_main_option(
        "query",
        glib::Char::from(b'\0'),
        glib::OptionFlags::NONE,
        glib::OptionArg::String,
        "Initial query",
        Some("QUERY"),
    );
    for (name, description, value_name) in [
        ("context", "Vigil context", "CONTEXT"),
        ("output", "Target output connector", "OUTPUT"),
        ("placement", "Launcher placement", "PLACEMENT"),
    ] {
        application.add_main_option(
            name,
            glib::Char::from(b'\0'),
            glib::OptionFlags::NONE,
            glib::OptionArg::String,
            description,
            Some(value_name),
        );
    }

    // Report invalid invocations in the calling terminal even when the primary
    // process belongs to the compositor.
    application.connect_handle_local_options(|_, options| match cli_from_options(options) {
        Ok(_) => std::ops::ControlFlow::Continue(()),
        Err(error) => {
            eprintln!("{error}");
            std::ops::ControlFlow::Break(glib::ExitCode::FAILURE)
        }
    });

    // Remote shortcut invocations must reach the primary process before doing
    // any indexing. Startup runs only in the primary GApplication instance.
    application.connect_startup(move |_| {
        if profiling_enabled() {
            eprintln!(
                "[luma-profile] application startup={:.2}ms",
                started.elapsed().as_secs_f64() * 1_000.0
            );
        }
        let _ = APP_CONFIG.set(Arc::new(ConfigStore::load()));
    });
    let resident = RefCell::new(None);
    let sources = Rc::new(RefCell::new(None::<(std::time::Instant, Arc<Sources>)>));
    let last_launch = Rc::new(RefCell::new(None::<Cli>));
    let last_window = last_launch.clone();
    application.connect_window_removed(move |_, window| {
        if window.title().as_deref() == Some("Luma") {
            last_window.take();
        }
    });
    application.connect_command_line(move |app, command_line| {
        let mut cli = match cli_from_options(&command_line.options_dict()) {
            Ok(cli) => cli,
            Err(error) => {
                eprintln!("{error}");
                return glib::ExitCode::FAILURE;
            }
        };
        let config = app_config().expect("primary startup config");
        if command_line.is_remote() && config.reload() {
            sources.take();
        }
        let current = config.current();
        let idle_seconds = current.ui.idle_timeout_seconds;
        app.set_inactivity_timeout(idle_seconds.saturating_mul(1_000));
        if idle_seconds == 0 {
            resident.take();
        }
        if cli.background {
            if idle_seconds > 0 {
                resident.borrow_mut().get_or_insert_with(|| {
                    if app.windows().is_empty() {
                        // Realizing a hidden window initializes GTK's chosen renderer
                        // without mapping a surface or taking keyboard focus.
                        let warmup = gtk4::Window::new();
                        gtk4::prelude::WidgetExt::realize(&warmup);
                        warmup.destroy();
                    }
                    app.hold()
                });
            }
            return glib::ExitCode::SUCCESS;
        }
        let mode = cli.mode.unwrap_or(current.default_mode);
        cli.mode = Some(mode);
        let launcher_windows = app
            .windows()
            .into_iter()
            .filter(|window| window.title().as_deref() == Some("Luma"))
            .collect::<Vec<_>>();
        let toggle_closed = cli.toggle
            && launcher_windows.iter().any(|window| window.is_visible())
            && last_launch
                .borrow()
                .as_ref()
                .is_some_and(|previous| same_launch_request(previous, &cli));
        for window in launcher_windows {
            window.close();
        }
        if toggle_closed {
            return glib::ExitCode::SUCCESS;
        }
        // Share indexes across quick toggles and release them while idle, including
        // in a resident process. A visible window owns its own reference.
        let sources = {
            let mut cache = sources.borrow_mut();
            if cache
                .as_ref()
                .is_none_or(|(loaded, _)| loaded.elapsed() >= SOURCE_CACHE_LIFETIME)
            {
                let loaded = std::time::Instant::now();
                *cache = Some((loaded, Arc::new(Sources::new(config))));
                let sources = sources.clone();
                glib::timeout_add_local_once(SOURCE_CACHE_LIFETIME, move || {
                    let mut cache = sources.borrow_mut();
                    if cache
                        .as_ref()
                        .is_some_and(|(created, _)| *created == loaded)
                    {
                        cache.take();
                    }
                });
            }
            cache.as_ref().expect("initialized source cache").1.clone()
        };
        if cli.context.is_none() {
            let query = QueryInput::parse(cli.query.as_deref().unwrap_or_default(), mode);
            sources.prepare_apps(&query);
        }
        last_launch.replace(Some(cli.clone()));
        // Complete the handoff before presenting Luma, so a late close request
        // cannot dismiss a settings page subsequently opened from the launcher.
        let _ = CockpitClient::from_env().and_then(|client| client.close_control_center());
        build_ui(
            app,
            mode,
            cli.query,
            sources,
            cli.context,
            cli.output,
            cli.placement,
        );
        glib::ExitCode::SUCCESS
    });

    application.run_with_args(&args)
}

fn cli_from_options(options: &glib::VariantDict) -> Result<Cli> {
    let background = options.lookup::<bool>("background")?.unwrap_or(false);
    if background
        && ["toggle", "mode", "query", "context", "output", "placement"]
            .iter()
            .any(|key| options.contains(key))
    {
        anyhow::bail!("--background must be used on its own");
    }
    let string_option = |name: &str| -> Result<Option<String>> {
        options
            .lookup::<String>(name)
            .map_err(|error| anyhow::anyhow!("invalid --{name} value: {error}"))
    };
    let mode = string_option("mode")?
        .map(|value| {
            SearchMode::from_str(&value, true)
                .map_err(|error| anyhow::anyhow!("invalid --mode value: {error}"))
        })
        .transpose()?;
    let context = string_option("context")?
        .map(|value| {
            DesktopContext::from_str(&value, true)
                .map_err(|error| anyhow::anyhow!("invalid --context value: {error}"))
        })
        .transpose()?;
    let placement = string_option("placement")?
        .map(|value| {
            LauncherPlacement::from_str(&value, true)
                .map_err(|error| anyhow::anyhow!("invalid --placement value: {error}"))
        })
        .transpose()?
        .unwrap_or_default();
    Ok(Cli {
        background,
        toggle: options.lookup::<bool>("toggle")?.unwrap_or(false),
        mode,
        query: string_option("query")?,
        context,
        output: string_option("output")?,
        placement,
    })
}

fn same_launch_request(previous: &Cli, next: &Cli) -> bool {
    previous.mode == next.mode
        && previous.context == next.context
        && previous.query == next.query
        && previous.placement == next.placement
        && (next.output.is_none() || previous.output == next.output)
}

fn configure_gdk_backend() {
    if std::env::var_os("GDK_BACKEND").is_some() {
        return;
    }

    if let Some(backend) = gdk_backend_for_session(
        std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        std::env::var_os("DISPLAY").is_some(),
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
    ) {
        // GTK reads this very early during application startup. We set it
        // before any GTK objects are constructed so the runtime picks the
        // compositor that matches the current session instead of guessing from
        // stray mixed-session environment variables.
        unsafe {
            std::env::set_var("GDK_BACKEND", backend);
        }
    }
}

fn gdk_backend_for_session(
    session_type: Option<&str>,
    display_set: bool,
    wayland_display_set: bool,
) -> Option<&'static str> {
    match session_type.map(|value| value.to_ascii_lowercase()) {
        Some(session) if session == "x11" => display_set.then_some("x11"),
        Some(session) if session == "wayland" => wayland_display_set.then_some("wayland"),
        _ => {
            if wayland_display_set && !display_set {
                Some("wayland")
            } else if display_set {
                Some("x11")
            } else {
                None
            }
        }
    }
}

fn build_ui(
    app: &Application,
    mode: SearchMode,
    initial_query: Option<String>,
    sources: Arc<Sources>,
    context: Option<DesktopContext>,
    output: Option<String>,
    placement: LauncherPlacement,
) {
    let started = std::time::Instant::now();
    let config = app_config()
        .map(|store| store.current())
        .unwrap_or_default();
    let window = ApplicationWindow::builder()
        .application(app)
        .default_width(config.ui.width_px)
        .default_height(config.ui.height_px)
        .decorated(false)
        .resizable(false)
        .title("Luma")
        .build();

    if config.ui.use_layer_shell && layer_shell_supported() {
        window.init_layer_shell();
        window.set_layer(gtk4_layer_shell::Layer::Overlay);
        // The launcher should behave like a modal overlay. On-demand focus is
        // compositor-defined and can leave the entry without a working key grab.
        window.set_keyboard_mode(gtk4_layer_shell::KeyboardMode::Exclusive);
        window.set_namespace(Some("Luma"));
        window.set_anchor(gtk4_layer_shell::Edge::Top, true);
        match placement {
            LauncherPlacement::Bar => {
                window.set_anchor(gtk4_layer_shell::Edge::Right, true);
                window.set_margin(gtk4_layer_shell::Edge::Top, 5);
                window.set_margin(gtk4_layer_shell::Edge::Right, 5);
            }
            LauncherPlacement::BarStart => {
                window.set_anchor(gtk4_layer_shell::Edge::Left, true);
                window.set_margin(gtk4_layer_shell::Edge::Top, 5);
                window.set_margin(gtk4_layer_shell::Edge::Left, 5);
            }
            LauncherPlacement::Center => {
                window.set_margin(gtk4_layer_shell::Edge::Top, config.ui.top_margin_px);
            }
        }
        if let Some(monitor) = output.as_deref().and_then(monitor_for_connector) {
            window.set_monitor(Some(&monitor));
        }
    }

    apply_css();
    let previous_focus_target = Rc::new(focused_window_target());

    let outer = GtkBox::new(Orientation::Vertical, 10);
    outer.add_css_class("launcher-shell");
    if placement != LauncherPlacement::Center {
        outer.add_css_class("launcher-from-bar");
    }
    outer.set_halign(Align::Center);
    outer.set_size_request(config.ui.width_px, -1);
    outer.set_margin_top(config.ui.surface_margin_px);
    outer.set_margin_bottom(LAUNCHER_SURFACE_MARGIN_BOTTOM_PX);
    outer.set_margin_start(config.ui.surface_margin_px);
    outer.set_margin_end(config.ui.surface_margin_px);

    let entry = Entry::builder()
        .placeholder_text(placeholder_for_mode(mode))
        .build();
    entry.add_css_class("launcher-entry");
    entry.set_icon_from_icon_name(
        gtk4::EntryIconPosition::Primary,
        Some("system-search-symbolic"),
    );
    if let Some(query) = initial_query.as_deref() {
        entry.set_text(query);
    }

    let entry_overlay = Overlay::new();
    entry_overlay.set_child(Some(&entry));
    let search_spinner = Spinner::builder()
        .halign(Align::End)
        .valign(Align::Center)
        .margin_end(14)
        .build();
    search_spinner.add_css_class("launcher-search-spinner");
    search_spinner.set_visible(false);
    search_spinner.set_tooltip_text(Some("Background search is still running"));
    entry_overlay.add_overlay(&search_spinner);

    let list = ListBox::new();
    list.set_selection_mode(SelectionMode::Single);
    list.add_css_class("launcher-results");

    let scroller = ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .min_content_height(300)
        .child(&list)
        .build();
    scroller.add_css_class("launcher-scroller");
    let context_header = ContextHeader::new(context);
    let context_open_button = context_header.open_button.clone();

    outer.append(&entry_overlay);
    outer.append(&context_header.root);
    let wallpaper_controls =
        ui::wallpapers::WallpaperControls::new(&config.integrations.wallpapers);
    *sources.wallpaper_session.lock().unwrap() = Default::default();
    outer.append(&wallpaper_controls.root);
    outer.append(&scroller);
    window.set_child(Some(&outer));

    let current_results = Rc::new(RefCell::new(Vec::<ResultItem>::new()));
    let add_password_draft = Rc::new(RefCell::new(None::<AddPasswordDraft>));
    let navigation = SearchNavigation::new(
        &entry,
        if context.is_some() {
            SearchMode::Controls
        } else {
            mode
        },
    );
    outer.insert_child_after(&navigation.root, Some(&entry_overlay));
    let clipboard_url = Rc::new(RefCell::new(None::<String>));
    let search = SearchController::new(
        window.clone(),
        entry.clone(),
        search_spinner.clone(),
        sources.clone(),
        list.clone(),
        scroller.clone(),
        current_results.clone(),
        clipboard_url.clone(),
        add_password_draft.clone(),
        if context.is_some() {
            SearchMode::Controls
        } else {
            mode
        },
        context,
        output,
        context_header,
        wallpaper_controls.clone(),
    );
    let source_counts_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Automatic)
        .vscrollbar_policy(gtk4::PolicyType::Never)
        .min_content_height(36)
        .child(&search.source_counts)
        .build();
    search.source_counts.set_visible(false);
    search
        .source_counts
        .bind_property("visible", &source_counts_scroll, "visible")
        .sync_create()
        .build();
    outer.insert_child_after(&source_counts_scroll, Some(&navigation.root));

    search.start_update_poller();
    search.install_level_sink();
    let controller = search.clone();
    let mut window_signals = wallpaper_controls
        .connect(sources.wallpaper_session.clone(), move || {
            controller.refresh()
        });
    if let Some(context) = context {
        let search_for_open = search.clone();
        let handler = context_open_button.connect_clicked(move |_| {
            search_for_open.open_cockpit_context(context);
        });
        window_signals.push((
            context_open_button.clone().upcast::<glib::Object>(),
            handler,
        ));
    }

    if profiling_enabled() {
        install_frame_profiler(&window);
    }

    {
        let search = search.clone();
        let add_password_draft = add_password_draft.clone();
        let navigation = navigation.clone();
        let handler = entry.connect_changed(move |_| {
            navigation
                .root
                .set_sensitive(add_password_draft.borrow().is_none());
            if add_password_draft.borrow().is_some() {
                return;
            }

            search.refresh();
        });
        window_signals.push((entry.clone().upcast::<glib::Object>(), handler));
    }

    {
        let list = list.clone();
        let status_list = list.clone();
        let scroller = scroller.clone();
        let window = window.clone();
        let sources = sources.clone();
        let entry = entry.clone();
        let add_password_draft = add_password_draft.clone();
        let current_results = current_results.clone();
        let previous_focus_target = previous_focus_target.clone();
        let search_for_activation = search.clone();
        let handler = list.connect_row_activated(move |_, row| {
            let state = search_for_activation.state.borrow();
            if state.presentation == ResultsPresentation::Search && state.local_results.is_none() {
                return;
            }
            drop(state);
            let item = {
                let results = current_results.borrow();
                results.get(row.index() as usize).cloned()
            };
            if let Some(item) = item {
                if activate_cockpit_item(&search_for_activation, &item) {
                    return;
                }
                activate_item(
                    &search_for_activation,
                    &window,
                    &sources,
                    item,
                    &status_list,
                    &scroller,
                    &current_results,
                    &entry,
                    &add_password_draft,
                    previous_focus_target.as_ref().as_ref(),
                );
            }
        });
        window_signals.push((list.clone().upcast::<glib::Object>(), handler));
    }

    {
        let list = list.clone();
        let status_list = list.clone();
        let scroller = scroller.clone();
        let window = window.clone();
        let sources = sources.clone();
        let activate_entry = entry.clone();
        let current_results = current_results.clone();
        let previous_focus_target = previous_focus_target.clone();
        let add_password_draft = add_password_draft.clone();
        let search_for_activation = search.clone();
        let handler = entry.connect_activate(move |_| {
            {
                let mut state = search_for_activation.state.borrow_mut();
                if search_results_pending(
                    &state,
                    !current_results.borrow().is_empty(),
                    search_for_activation.spinner.is_visible(),
                ) {
                    state.activate_when_ready = true;
                    return;
                }
            }
            if add_password_draft.borrow().is_some() {
                advance_add_password_flow(
                    &activate_entry,
                    &sources,
                    &status_list,
                    &scroller,
                    &current_results,
                    &add_password_draft,
                    mode,
                );
                return;
            }

            let query = activate_entry.text().to_string();
            let selected = {
                let results = current_results.borrow();
                list.selected_row()
                    .and_then(|row| results.get(row.index() as usize).cloned())
                    .or_else(|| {
                        if query.is_empty() {
                            None
                        } else {
                            results.first().cloned()
                        }
                    })
            };

            if let Some(item) = selected {
                if activate_cockpit_item(&search_for_activation, &item) {
                    return;
                }
                activate_item(
                    &search_for_activation,
                    &window,
                    &sources,
                    item,
                    &status_list,
                    &scroller,
                    &current_results,
                    &activate_entry,
                    &add_password_draft,
                    previous_focus_target.as_ref().as_ref(),
                );
            }
        });
        window_signals.push((entry.clone().upcast::<glib::Object>(), handler));
    }

    let navigation_for_focus = navigation.clone();
    {
        let entry = entry.clone();
        let list = list.clone();
        let scroller = scroller.clone();
        let current_results = current_results.clone();
        let keys = EventControllerKey::new();
        // Reserve launcher shortcuts before GtkEntry consumes Ctrl+Delete.
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let key_window = window.clone();
        let search_keys = search.clone();
        let handler = keys.connect_key_pressed(move |_, key, _, modifiers| {
            if navigation.activate_shortcut(key, modifiers) {
                return glib::Propagation::Stop;
            }
            if navigation.picker_visible() {
                return glib::Propagation::Proceed;
            }
            if modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
                if key == gdk::Key::r && accepts_automatic_refresh(&search_keys.state.borrow()) {
                    search_keys.refresh();
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Delete && accepts_automatic_refresh(&search_keys.state.borrow())
                {
                    let item = list.selected_row().and_then(|row| {
                        current_results.borrow().get(row.index() as usize).cloned()
                    });
                    if let Some(key) = item.and_then(|item| item.prediction_key) {
                        match prediction::shared().lock().unwrap().forget(&key) {
                            Ok(()) => search_keys.refresh(),
                            Err(error) => search_keys
                                .show_submenu_status(action_failure_result(&error.to_string())),
                        }
                    }
                    return glib::Propagation::Stop;
                }
            }
            match key {
                gdk::Key::Escape => {
                    key_window.close();
                    glib::Propagation::Stop
                }
                gdk::Key::Down => {
                    let result_count = current_results.borrow().len() as i32;
                    move_selection(&list, &scroller, 1, result_count);
                    entry.grab_focus();
                    glib::Propagation::Stop
                }
                gdk::Key::Up => {
                    let result_count = current_results.borrow().len() as i32;
                    move_selection(&list, &scroller, -1, result_count);
                    entry.grab_focus();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        window_signals.push((keys.clone().upcast::<glib::Object>(), handler));
        window.add_controller(keys);
    }

    {
        // With nothing typed, arrows adjust a selected level slider. Capture
        // runs before the entry, which would otherwise take them for its cursor.
        let entry = entry.clone();
        let list = list.clone();
        let levels = EventControllerKey::new();
        levels.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let handler = levels.connect_key_pressed(move |_, key, _, _| {
            let delta = match key {
                gdk::Key::Left => -5.0,
                gdk::Key::Right => 5.0,
                _ => return glib::Propagation::Proceed,
            };
            if entry.text().is_empty()
                && list
                    .selected_row()
                    .is_some_and(|row| nudge_level(row.index().max(0) as usize, delta))
            {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        window_signals.push((levels.clone().upcast::<glib::Object>(), handler));
        window.add_controller(levels);
    }

    {
        let focus_armed = Rc::new(Cell::new(false));

        {
            let focus_armed = focus_armed.clone();
            entry.connect_has_focus_notify(move |entry| {
                if entry.has_focus() {
                    focus_armed.set(true);
                }
            });
        }

        {
            let focus_armed = focus_armed.clone();
            window.connect_is_active_notify(move |window| {
                if focus_armed.get()
                    && !window.is_active()
                    && window.is_visible()
                    && !navigation_for_focus.picker_visible()
                {
                    window.close();
                }
            });
        }
    }

    // A warm application outlives each window. Disconnect callbacks holding
    // that window's controller, and discard query/submenu data on every close.
    let cleanup = RefCell::new(Some((window_signals, search.clone())));
    window.connect_close_request(move |_| {
        if let Some((signals, search)) = cleanup.borrow_mut().take() {
            for (object, handler) in signals {
                object.disconnect(handler);
            }
            search.pause_search_updates();
            clear_level_controls();
            search.current_results.borrow_mut().clear();
            search.add_password_draft.replace(None);
            search.clipboard_url.replace(None);
            search.entry.set_text("");
            while let Some(row) = search.list.first_child() {
                search.list.remove(&row);
            }
        }
        glib::Propagation::Proceed
    });

    search.refresh();
    window.present();
    request_initial_focus(&window, &entry);
    schedule_clipboard_url_loads(&search);
    if profiling_enabled() {
        eprintln!(
            "[luma-profile] ui build={:.2}ms",
            started.elapsed().as_secs_f64() * 1_000.0
        );
    }
}

fn schedule_clipboard_url_loads(search: &SearchController) {
    for delay_ms in [80_u64, 220, 500] {
        let search = search.clone();
        glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
            if !search.window.is_visible() || search.clipboard_url.borrow().is_some() {
                return;
            }
            load_clipboard_url(&search);
        });
    }
}

fn load_clipboard_url(search: &SearchController) {
    let Some(display) = gdk::Display::default() else {
        return;
    };

    let search = search.clone();
    display
        .clipboard()
        .read_text_async(None::<&gio::Cancellable>, move |result| {
            if !search.window.is_visible() {
                return;
            }
            let Ok(Some(text)) = result else {
                return;
            };
            let text = text.trim();
            if text.is_empty() {
                return;
            }

            search.clipboard_url.replace(Some(text.to_string()));
            if search.add_password_draft.borrow().is_none() {
                search.refresh_if_searching();
            }
        });
}

fn request_initial_focus(window: &ApplicationWindow, entry: &Entry) {
    for delay_ms in [0_u64, 25, 100, 250] {
        let window = window.clone();
        let entry = entry.clone();
        glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
            if !window.is_visible() || entry.has_focus() {
                return;
            }

            window.present();
            entry.grab_focus_without_selecting();
        });
    }
}

fn activate_item(
    search: &SearchController,
    window: &ApplicationWindow,
    sources: &Sources,
    item: ResultItem,
    list: &ListBox,
    scroller: &ScrolledWindow,
    current_results: &Rc<RefCell<Vec<ResultItem>>>,
    entry_widget: &Entry,
    add_password_draft: &Rc<RefCell<Option<AddPasswordDraft>>>,
    previous_focus_target: Option<&WindowFocusTarget>,
) {
    if matches!(item.action, Action::ReturnToSearch) {
        search.refresh();
        return;
    }

    if let Action::Power {
        operation,
        confirmed: false,
    } = item.action
    {
        if power_requires_confirmation(operation) {
            let results = power_confirmation_results(operation);
            search.show_submenu_results(results);
            return;
        }
    }

    if let Action::Password {
        entry,
        operation: PasswordOperation::Inspect,
    } = &item.action
    {
        match load_pass_credential(entry) {
            Ok(credential) => {
                let results = inspected_password_results(&credential);
                search.show_submenu_results(results);
            }
            Err(error) => {
                search.show_submenu_status(action_failure_result(&error.root_cause().to_string()))
            }
        }
        return;
    }

    if let Action::TimerActions { id, label, paused } = &item.action {
        search.show_submenu_results(sources::timer_action_results(id, label, *paused));
        return;
    }

    if let Action::NotificationActions {
        id,
        summary,
        actionable,
        actions,
    } = &item.action
    {
        search.show_submenu_results(sources::notification_action_results(
            *id,
            summary,
            *actionable,
            actions,
        ));
        return;
    }

    if let Action::PasswordActions { entry } = &item.action {
        match load_pass_credential(entry) {
            Ok(credential) => {
                let results = inspected_password_results(&credential);
                search.show_submenu_results(results);
            }
            Err(error) => {
                search.show_submenu_status(action_failure_result(&error.root_cause().to_string()))
            }
        }
        return;
    }

    if let Action::PasswordFields { entry } = &item.action {
        match load_pass_credential(entry) {
            Ok(credential) => search.show_submenu_results(password_field_results(&credential)),
            Err(error) => {
                search.show_submenu_status(action_failure_result(&error.root_cause().to_string()))
            }
        }
        return;
    }

    if let Action::PasswordFieldActions { entry, field } = &item.action {
        match load_pass_credential(entry)
            .and_then(|credential| password_field_action_results(&credential, field))
        {
            Ok(results) => search.show_submenu_results(results),
            Err(error) => {
                search.show_submenu_status(action_failure_result(&error.root_cause().to_string()))
            }
        }
        return;
    }

    if let Action::AddPassword { entry, url } = &item.action {
        search.pause_search_updates();
        start_add_password_flow(
            entry_widget,
            list,
            scroller,
            current_results,
            add_password_draft,
            entry,
            url.clone(),
        );
        return;
    }

    if matches!(
        item.action,
        Action::SetWallpaper { .. }
            | Action::DesktopControl {
                operation: crate::model::DesktopControlOperation::ReapplyTheme
            }
    ) {
        if search.wallpaper_busy.replace(true) {
            return;
        }
        search.show_submenu_status(ResultItem {
            title: "Applying desktop appearance…".into(),
            subtitle: "Waiting for your configured integration".into(),
            ..Default::default()
        });
        search.entry.set_sensitive(false);
        search.wallpaper_controls.root.set_sensitive(false);
        let config = app_config()
            .map(|s| s.current().integrations.wallpapers)
            .unwrap_or_default();
        let action = item.action.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = match action {
                Action::SetWallpaper {
                    path,
                    output,
                    update_theme,
                } => sources::wallpapers::apply_wallpaper(&config, &path, &output, update_theme),
                _ => sources::wallpapers::regenerate_theme(&config),
            };
            let _ = tx.send(result.map_err(|error| format!("{error:#}")));
        });
        let controller = search.clone();
        let item = item.clone();
        glib::timeout_add_local(Duration::from_millis(30), move || {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(_) => Err("Wallpaper worker stopped unexpectedly".into()),
            };
            controller.wallpaper_busy.set(false);
            controller.entry.set_sensitive(true);
            controller.wallpaper_controls.root.set_sensitive(true);
            if controller.window.is_visible() {
                match result {
                    Ok(()) => {
                        controller.sources.record_activation(&item);
                        controller.window.close();
                    }
                    Err(error) => controller.show_submenu_status(wallpaper_failure_result(&error)),
                }
            }
            glib::ControlFlow::Break
        });
        return;
    }

    if let Err(error) = execute_action(window, item.action.clone(), previous_focus_target) {
        show_status_result(
            list,
            scroller,
            current_results,
            action_failure_result(&error.root_cause().to_string()),
        );
    } else {
        sources.record_activation(&item);
    }
}

fn wallpaper_failure_result(error: &str) -> ResultItem {
    let (title, detail) = error
        .split_once(": ")
        .unwrap_or(("Desktop appearance update failed", error));
    ResultItem {
        title: title.into(),
        subtitle: detail.into(),
        source: "Wallpapers",
        icon_name: "dialog-error-symbolic".into(),
        ..Default::default()
    }
}

fn start_add_password_flow(
    entry_widget: &Entry,
    list: &ListBox,
    scroller: &ScrolledWindow,
    current_results: &Rc<RefCell<Vec<ResultItem>>>,
    add_password_draft: &Rc<RefCell<Option<AddPasswordDraft>>>,
    new_entry: &str,
    prefilled_url: Option<String>,
) {
    let draft = AddPasswordDraft {
        entry: new_entry.trim().to_string(),
        username: None,
        url: prefilled_url,
        step: AddPasswordStep::Username,
    };
    add_password_draft.replace(Some(draft.clone()));
    entry_widget.set_placeholder_text(Some("Optional username or email"));
    entry_widget.set_text("");
    entry_widget.grab_focus();
    show_status_result(
        list,
        scroller,
        current_results,
        add_password_prompt_result(
            &format!("Username/email for {}", draft.entry),
            "Leave blank and press Enter to use the entry basename",
        ),
    );
}

fn advance_add_password_flow(
    entry_widget: &Entry,
    sources: &Sources,
    list: &ListBox,
    scroller: &ScrolledWindow,
    current_results: &Rc<RefCell<Vec<ResultItem>>>,
    add_password_draft: &Rc<RefCell<Option<AddPasswordDraft>>>,
    mode: SearchMode,
) {
    let input = entry_widget.text().trim().to_string();
    let mut draft_ref = add_password_draft.borrow_mut();
    let Some(draft) = draft_ref.as_mut() else {
        return;
    };

    match draft.step {
        AddPasswordStep::Username => {
            draft.username = non_empty_string(&input);
            if draft.url.is_some() {
                let draft = draft.clone();
                drop(draft_ref);
                finish_add_password_flow(
                    entry_widget,
                    sources,
                    list,
                    scroller,
                    current_results,
                    add_password_draft,
                    mode,
                    draft,
                );
                return;
            }

            draft.step = AddPasswordStep::Url;
            let title = format!("URL for {}", draft.entry);
            drop(draft_ref);
            entry_widget.set_placeholder_text(Some("Optional URL"));
            entry_widget.set_text("");
            show_status_result(
                list,
                scroller,
                current_results,
                add_password_prompt_result(
                    &title,
                    "Leave blank and press Enter to save without a URL",
                ),
            );
        }
        AddPasswordStep::Url => {
            draft.url = non_empty_string(&input);
            let draft = draft.clone();
            drop(draft_ref);
            finish_add_password_flow(
                entry_widget,
                sources,
                list,
                scroller,
                current_results,
                add_password_draft,
                mode,
                draft,
            );
        }
    }
}

fn finish_add_password_flow(
    entry_widget: &Entry,
    sources: &Sources,
    list: &ListBox,
    scroller: &ScrolledWindow,
    current_results: &Rc<RefCell<Vec<ResultItem>>>,
    add_password_draft: &Rc<RefCell<Option<AddPasswordDraft>>>,
    mode: SearchMode,
    draft: AddPasswordDraft,
) {
    entry_widget.set_placeholder_text(Some(placeholder_for_mode(mode)));
    entry_widget.set_text("");
    add_password_draft.replace(None);

    match create_generated_password_entry(sources, &draft) {
        Ok(credential) => {
            let results = inspected_password_results(&credential);
            rebuild_results(list, scroller, &results, None);
            current_results.replace(results);
        }
        Err(error) => show_status_result(
            list,
            scroller,
            current_results,
            action_failure_result(&error.root_cause().to_string()),
        ),
    }
}

fn create_generated_password_entry(
    sources: &Sources,
    draft: &AddPasswordDraft,
) -> Result<Credential> {
    validate_new_password_entry(&draft.entry)?;
    if sources.password_entry_exists(&draft.entry) || pass_entry_exists_on_disk(&draft.entry)? {
        anyhow::bail!("password entry already exists");
    }

    let password = generate_password()?;
    let content =
        format_generated_pass_entry(&password, draft.username.as_deref(), draft.url.as_deref());
    run_program_input(pass_insert_command(&draft.entry, &content))?;
    sources.refresh_pass_entries();
    parse_credential(&draft.entry, &content)
}

fn validate_new_password_entry(entry: &str) -> Result<()> {
    if entry.trim().is_empty() {
        anyhow::bail!("password entry name cannot be empty");
    }
    if entry.starts_with('/') {
        anyhow::bail!("password entry name must be relative");
    }
    if entry
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        anyhow::bail!("password entry name contains an invalid path component");
    }
    Ok(())
}

fn pass_entry_exists_on_disk(entry: &str) -> Result<bool> {
    validate_new_password_entry(entry)?;
    let Some(store_dir) = password_store_dir() else {
        return Ok(false);
    };
    Ok(store_dir.join(format!("{entry}.gpg")).exists())
}

fn password_store_dir() -> Option<std::path::PathBuf> {
    app_config()
        .and_then(|config| {
            config
                .current()
                .integrations
                .password_store_dir
                .and_then(|value| {
                    let trimmed = value.trim().to_string();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(std::path::PathBuf::from(trimmed))
                    }
                })
        })
        .or_else(|| std::env::var_os("PASSWORD_STORE_DIR").map(std::path::PathBuf::from))
        .or_else(|| dirs::home_dir().map(|home| home.join(".password-store")))
}

fn non_empty_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn add_password_prompt_result(title: &str, subtitle: &str) -> ResultItem {
    ResultItem {
        prediction_key: None,
        title: title.to_string(),
        subtitle: subtitle.to_string(),
        source: "Passwords",
        icon_name: "dialog-password-symbolic".to_string(),
        score: 0,
        action: Action::None,
        ..Default::default()
    }
}

fn show_status_result(
    list: &ListBox,
    scroller: &ScrolledWindow,
    current_results: &Rc<RefCell<Vec<ResultItem>>>,
    item: ResultItem,
) {
    let results = vec![item];
    rebuild_results(list, scroller, &results, None);
    current_results.replace(results);
}

fn action_failure_result(message: &str) -> ResultItem {
    ResultItem {
        prediction_key: None,
        title: format!("Action failed: {message}"),
        subtitle: String::new(),
        source: "Status",
        icon_name: "dialog-error-symbolic".to_string(),
        score: 0,
        action: Action::None,
        ..Default::default()
    }
}

fn execute_action(
    window: &ApplicationWindow,
    action: Action,
    previous_focus_target: Option<&WindowFocusTarget>,
) -> Result<()> {
    match action {
        Action::LaunchApp { desktop_id } => launch_desktop_app(&desktop_id)?,
        Action::FocusWindow { target } => {
            let status = focus_window(&target).context("failed to focus selected window")?;
            if !status.success() {
                anyhow::bail!("window focus command failed");
            }
        }
        Action::OpenFile { path } => {
            let file = gio::File::for_path(path);
            gio::AppInfo::launch_default_for_uri(&file.uri(), gio::AppLaunchContext::NONE)
                .context("failed to open file")?;
        }
        Action::Ssh { host } => launch_ssh(&host)?,
        Action::OpenConfigPanel => open_config_panel(window)?,
        Action::CopyPass { entry } => {
            copy_pass_entry(&entry)?;
            window.close();
            return Ok(());
        }
        Action::Password { entry, operation } => {
            execute_password_operation(window, &entry, operation, previous_focus_target)?;
            return Ok(());
        }
        Action::PasswordActions { .. }
        | Action::PasswordFields { .. }
        | Action::PasswordFieldActions { .. } => {
            anyhow::bail!("password action menu must open from the launcher UI");
        }
        Action::AddPassword { .. } => {
            anyhow::bail!("password creation must start from the launcher UI");
        }
        Action::RunCommand { command } => {
            Command::new("sh")
                .args(["-lc", &command])
                .spawn()
                .context("failed to spawn command")?;
        }
        Action::Power { operation, .. } => {
            execute_power_operation(operation)?;
        }
        Action::DesktopControl { operation } => {
            execute_desktop_control_operation(&operation)?;
        }
        Action::CockpitControl { .. } | Action::OpenCockpitContext { .. } => {
            anyhow::bail!("cockpit actions must run through the launcher integration controller");
        }
        Action::InstallPackage { package, manager } => {
            launch_package_install(manager, &package)?;
        }
        Action::WebSearch { query } => {
            let base = web_search_url();
            let url = format!("{base}{}", urlencoding::encode(&query));
            gio::AppInfo::launch_default_for_uri(&url, gio::AppLaunchContext::NONE)
                .context("failed to open search URL")?;
        }
        Action::OpenUrl { url } => {
            open_mail_or_url(&url)?;
        }
        Action::CopyText { text } => {
            copy_to_clipboard(&text);
        }
        Action::RestoreClipboard { entry } => {
            sources::restore_clipboard_entry(&entry)
                .context("failed to restore clipboard entry")?;
        }
        Action::Vigil { command } => execute_vigil_command(command)?,
        Action::SetWallpaper { .. } => {
            anyhow::bail!("wallpaper actions must run through the UI controller")
        }
        Action::TimerActions { .. } | Action::NotificationActions { .. } => {
            anyhow::bail!("Vigil action menus must open from the launcher UI");
        }
        Action::ReturnToSearch => {
            anyhow::bail!("return-to-search must be handled by the launcher UI");
        }
        Action::None => return Ok(()),
    }

    window.close();
    Ok(())
}

fn execute_vigil_command(command: VigilCommand) -> Result<()> {
    let client = CockpitClient::from_env()?;
    match command {
        VigilCommand::StartTimer {
            label,
            duration_seconds,
        } => client.start_timer(label, duration_seconds),
        VigilCommand::PauseTimer { id } => client.pause_timer(id),
        VigilCommand::ResumeTimer { id } => client.resume_timer(id),
        VigilCommand::CancelTimer { id } => client.cancel_timer(id),
        VigilCommand::InvokeNotification { id, action_key } => {
            client.invoke_notification(id, action_key)
        }
        VigilCommand::DismissNotification { id } => client.dismiss_notification(id),
    }
    .context("Vigil did not accept the request")
}

fn spawn_optional_command(program: &str, args: &[&str]) -> Result<Option<std::process::Child>> {
    match Command::new(program).args(args).spawn() {
        Ok(child) => Ok(Some(child)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to spawn {program}")),
    }
}

fn command_exists(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            let path = dir.join(program);
            path.is_file() && is_executable(&path)
        })
    })
}

fn launch_desktop_app(desktop_id: &str) -> Result<()> {
    if let Some(app) = gio::DesktopAppInfo::new(desktop_id) {
        app.launch(&[], gio::AppLaunchContext::NONE)
            .context("failed to launch desktop app")?;
        return Ok(());
    }

    let app = gio::AppInfo::all()
        .into_iter()
        .find(|app| app.id().as_deref() == Some(desktop_id))
        .context("desktop application no longer exists")?;
    app.launch(&[], gio::AppLaunchContext::NONE)
        .context("failed to launch desktop app")?;
    Ok(())
}

fn launch_ssh(host: &str) -> Result<()> {
    let terminal = launcher_terminal();

    Command::new(&terminal)
        .args(["-e", "ssh", host])
        .spawn()
        .context("failed to launch ssh session")?;
    Ok(())
}

fn launcher_terminal() -> String {
    app_config()
        .and_then(|config| {
            let value = config.current().integrations.ssh_terminal;
            let trimmed = value.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        })
        .or_else(|| {
            std::env::var("DOT_LAUNCHER_TERMINAL")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| default_ssh_terminal(dirs::home_dir().as_deref()))
}

fn launch_package_install(manager: PackageManager, package: &str) -> Result<()> {
    let terminal = launcher_terminal();
    let install_args = package_install_command(manager, package);
    Command::new(&terminal)
        .arg("-e")
        .args(install_args)
        .spawn()
        .context("failed to launch package install")?;
    Ok(())
}

fn package_install_command(manager: PackageManager, package: &str) -> Vec<&str> {
    match manager {
        PackageManager::Pacman => vec!["sudo", "pacman", "-S", package],
        PackageManager::Paru => vec!["paru", "-S", package],
    }
}

fn web_search_url() -> String {
    app_config()
        .map(|config| config.current().integrations.web_search_url)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            std::env::var("DOT_LAUNCHER_SEARCH_URL")
                .unwrap_or_else(|_| "https://duckduckgo.com/?q=".to_string())
        })
}

fn open_mail_or_url(url: &str) -> Result<()> {
    if let Some((action, message_id)) = parse_luma_mail_helper_uri(url) {
        let email_config = app_config_email_config();
        let Some(command) = evolution_helper_command(&email_config) else {
            anyhow::bail!("Evolution mail helper is not configured");
        };

        run_mail_helper_action(
            &command,
            &action,
            &message_id,
            email_config.evolution_helper_timeout_ms,
        )?;
        return Ok(());
    }

    match email_open_strategy(url, &app_config_email_config()) {
        EmailOpenStrategy::ThunderbirdUrl => {
            if spawn_optional_command("thunderbird", &[url])?.is_some() {
                return Ok(());
            }
        }
        EmailOpenStrategy::ThunderbirdFile(path) => {
            let path = path.to_string_lossy().to_string();
            if spawn_optional_command("thunderbird", &["-file", &path])?.is_some() {
                return Ok(());
            }
        }
        EmailOpenStrategy::EvolutionUrl => {
            if spawn_optional_command("evolution", &[url])?.is_some() {
                return Ok(());
            }
        }
        EmailOpenStrategy::EvolutionFile(path) => {
            let path = path.to_string_lossy().to_string();
            if spawn_optional_command("evolution", &["--component=mail", "--view", &path])?
                .is_some()
            {
                return Ok(());
            }
        }
        EmailOpenStrategy::DefaultUri => {}
    }

    gio::AppInfo::launch_default_for_uri(url, gio::AppLaunchContext::NONE)
        .context("failed to open mail or URL")
}

fn parse_luma_mail_helper_uri(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("luma-mail-eds://")?;
    let (action, query) = rest.split_once('?').unwrap_or((rest, ""));
    if action.trim().is_empty() {
        return None;
    }

    let mut message_id = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        if key == "message_id" {
            message_id = urlencoding::decode(value)
                .ok()
                .map(|value| value.into_owned());
            break;
        }
    }

    message_id.map(|message_id| (action.to_string(), message_id))
}

fn app_config_email_config() -> EmailConfig {
    app_config()
        .map(|config| config.current().integrations.email)
        .unwrap_or_default()
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum EmailOpenStrategy {
    ThunderbirdUrl,
    ThunderbirdFile(std::path::PathBuf),
    EvolutionUrl,
    EvolutionFile(std::path::PathBuf),
    DefaultUri,
}

fn email_open_strategy(url: &str, config: &EmailConfig) -> EmailOpenStrategy {
    if url.starts_with("imap-message://")
        || url.starts_with("mailbox-message://")
        || url.starts_with("message://")
    {
        return EmailOpenStrategy::ThunderbirdUrl;
    }

    if url.starts_with("mailto:") {
        return match preferred_mail_client(config) {
            Some(PreferredMailClient::Evolution) => EmailOpenStrategy::EvolutionUrl,
            Some(PreferredMailClient::Thunderbird) => EmailOpenStrategy::ThunderbirdUrl,
            None => EmailOpenStrategy::DefaultUri,
        };
    }

    if let Some(path) = file_uri_to_path(url) {
        return match preferred_mail_client(config) {
            Some(PreferredMailClient::Evolution) => EmailOpenStrategy::EvolutionFile(path),
            Some(PreferredMailClient::Thunderbird) => EmailOpenStrategy::ThunderbirdFile(path),
            None => EmailOpenStrategy::DefaultUri,
        };
    }

    EmailOpenStrategy::DefaultUri
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PreferredMailClient {
    Thunderbird,
    Evolution,
}

fn preferred_mail_client(config: &EmailConfig) -> Option<PreferredMailClient> {
    let thunderbird = config.thunderbird_enabled;
    let evolution = config.evolution_enabled;

    match config.preferred_backend {
        EmailBackendPreference::Thunderbird | EmailBackendPreference::Auto => {
            if thunderbird {
                Some(PreferredMailClient::Thunderbird)
            } else if evolution {
                Some(PreferredMailClient::Evolution)
            } else {
                None
            }
        }
        EmailBackendPreference::Evolution => {
            if evolution {
                Some(PreferredMailClient::Evolution)
            } else if thunderbird {
                Some(PreferredMailClient::Thunderbird)
            } else {
                None
            }
        }
        EmailBackendPreference::LocalMail => {
            if thunderbird {
                Some(PreferredMailClient::Thunderbird)
            } else if evolution {
                Some(PreferredMailClient::Evolution)
            } else {
                None
            }
        }
    }
}

fn file_uri_to_path(uri: &str) -> Option<std::path::PathBuf> {
    let file = gio::File::for_uri(uri);
    file.path()
}

fn placeholder_for_mode(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::All => "Search apps, windows, files, or actions",
        SearchMode::Apps => "Launch an application",
        SearchMode::Windows => "Switch to an active window",
        SearchMode::Files => "Search file names and contents",
        SearchMode::Ssh => "Search SSH hosts",
        SearchMode::Pass => "Search password-store entries",
        SearchMode::Email => "Search email messages",
        SearchMode::Commands => "Run a command",
        SearchMode::Web => "Search the web or open a URL",
        SearchMode::Calc => "Evaluate a libqalculate expression",
        SearchMode::Controls => "Search desktop controls",
        SearchMode::Packages => "Search pacman/paru packages",
        SearchMode::Keys => "Search keyboard shortcuts",
        SearchMode::Clipboard => "Search clipboard history",
        SearchMode::Timers => "Start a timer like 25m focus, or manage running timers",
        SearchMode::Notifications => "Search notifications",
        SearchMode::Wallpapers => "Pick a wallpaper for this display",
    }
}

fn copy_to_clipboard(text: &str) {
    if let Some(display) = gdk::Display::default() {
        display.clipboard().set_text(text);
    }
}

fn default_ssh_terminal(home: Option<&std::path::Path>) -> String {
    if let Some(home) = home {
        let launcher = home.join(".dotfiles/scripts/launch_kitty.sh");
        if is_executable(&launcher) {
            return launcher.to_string_lossy().to_string();
        }
    }

    "kitty".to_string()
}

fn is_executable(path: &std::path::Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };

    if !metadata.is_file() {
        return false;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EmailOpenStrategy, LAUNCHER_SHADOW_BLUR_PX, LAUNCHER_SHADOW_Y_OFFSET_PX,
        LAUNCHER_SURFACE_MARGIN_BOTTOM_PX, LAUNCHER_SURFACE_MARGIN_PX, ResultsPresentation,
        SearchAsyncState, SearchUpdatePhase, accepts_automatic_refresh, accepts_search_update,
        action_failure_result, default_ssh_terminal, email_open_strategy,
        inspected_password_results, layer_shell_enabled, package_install_command,
        power_confirmation_results, power_requires_confirmation,
    };
    use crate::actions::{
        desktop_controls::desktop_control_commands, password::use_x11_type_backend,
        password::wayland_available_for_session,
    };
    use crate::config::{EmailBackendPreference, EmailConfig};
    use crate::model::{
        Action, DesktopControlOperation, PackageManager, PasswordOperation, PowerOperation,
        ResultItem, WindowFocusTarget,
    };
    use crate::password::parse_credential;
    use crate::ui::results::{
        background_processing_after_update, pending_deferred_results, preserved_selection_index,
        row_tooltip_text,
    };
    use crate::ui::theme::fallback_css;
    use std::fs::{self, File};

    #[test]
    fn repeated_launcher_shortcut_closes_but_a_different_purpose_switches() {
        use clap::Parser;
        let all = super::Cli::try_parse_from(["Luma", "--toggle"]).unwrap();
        let windows =
            super::Cli::try_parse_from(["Luma", "--toggle", "--mode", "windows"]).unwrap();
        assert!(super::same_launch_request(&all, &all));
        assert!(!super::same_launch_request(&all, &windows));
        let left = super::Cli::try_parse_from(["Luma", "--output", "DP-2"]).unwrap();
        let right = super::Cli::try_parse_from(["Luma", "--output", "DP-3"]).unwrap();
        assert!(!super::same_launch_request(&left, &right));
        assert!(super::same_launch_request(&left, &all));
    }

    #[test]
    fn prefers_launch_kitty_wrapper_when_it_is_executable() {
        let temp_home = std::env::temp_dir().join(format!(
            "Luma-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock")
                .as_nanos()
        ));
        let wrapper = temp_home.join(".dotfiles/scripts/launch_kitty.sh");
        fs::create_dir_all(wrapper.parent().expect("wrapper parent")).expect("create wrapper dir");
        File::create(&wrapper).expect("create wrapper");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&wrapper)
                .expect("wrapper metadata")
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&wrapper, permissions).expect("set executable bit");
        }

        assert_eq!(
            default_ssh_terminal(Some(&temp_home)),
            wrapper.to_string_lossy()
        );

        fs::remove_dir_all(&temp_home).expect("cleanup temp home");
    }

    #[test]
    fn falls_back_to_kitty_without_wrapper() {
        assert_eq!(default_ssh_terminal(None), "kitty");
    }

    #[test]
    fn package_install_command_uses_the_selected_manager() {
        assert_eq!(
            package_install_command(PackageManager::Paru, "visual-studio-code-bin"),
            vec!["paru", "-S", "visual-studio-code-bin"]
        );
        assert_eq!(
            package_install_command(PackageManager::Pacman, "firefox"),
            vec!["sudo", "pacman", "-S", "firefox"]
        );
    }

    fn selection_test_item(source: &'static str, title: &str) -> ResultItem {
        ResultItem {
            prediction_key: None,
            title: title.to_string(),
            subtitle: String::new(),
            source,
            icon_name: String::new(),
            score: 0,
            action: Action::None,
            ..Default::default()
        }
    }

    #[test]
    fn level_rows_keep_their_slider_while_the_live_value_moves() {
        let mut row = selection_test_item("Vigil", "Volume");
        row.level = Some(40);
        row.accessory = Some("40%".to_string());
        let mut moved = row.clone();
        moved.level = Some(55);
        moved.accessory = Some("55%".to_string());
        assert!(super::same_presentation(
            std::slice::from_ref(&row),
            std::slice::from_ref(&moved)
        ));
        let mut plain = moved.clone();
        plain.level = None;
        assert!(!super::same_presentation(&[row], &[plain]));
    }

    #[test]
    fn unchanged_live_results_keep_widgets_but_badges_and_status_changes_refresh() {
        let row = selection_test_item("Windows", "Firefox");
        assert!(super::same_presentation(
            std::slice::from_ref(&row),
            std::slice::from_ref(&row)
        ));
        let mut changed = row.clone();
        changed.accessory = Some("Muted".to_string());
        assert!(!super::same_presentation(
            std::slice::from_ref(&row),
            &[changed]
        ));
        let mut enabled = row.clone();
        enabled.action = Action::ReturnToSearch;
        assert!(!super::same_presentation(&[row], &[enabled]));
    }

    #[test]
    fn selection_follows_the_chosen_item_when_async_results_change_order() {
        let app = selection_test_item("Applications", "Reddit Client");
        let bookmark = selection_test_item("Bookmarks", "Reddit");
        let email = selection_test_item("Email", "Open email: Reddit digest");

        // The user had arrowed down to the bookmark in the immediate results;
        // the async email result then arrives and reorders the merged list.
        let merged = vec![app, email, bookmark.clone()];

        assert_eq!(preserved_selection_index(Some(&bookmark), &merged), 2);
    }

    #[test]
    fn selection_falls_back_to_top_when_previous_item_is_gone() {
        let bookmark = selection_test_item("Bookmarks", "Reddit");
        let merged = vec![
            selection_test_item("Applications", "Reddit Client"),
            selection_test_item("Email", "Open email: Reddit digest"),
        ];

        assert_eq!(preserved_selection_index(Some(&bookmark), &merged), 0);
    }

    #[test]
    fn selection_defaults_to_top_when_nothing_was_selected() {
        let merged = vec![selection_test_item("Applications", "Reddit Client")];

        assert_eq!(preserved_selection_index(None, &merged), 0);
    }

    #[test]
    fn pending_deferred_search_keeps_visible_results_without_searching_row() {
        let app = selection_test_item("Applications", "Reddit Client");

        let results = pending_deferred_results(vec![app.clone()]);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source, app.source);
        assert_eq!(results[0].title, app.title);
        assert!(
            results
                .iter()
                .all(|item| item.source != "Status" && !item.title.starts_with("Searching"))
        );
    }

    #[test]
    fn deferred_update_phase_finishes_processing_even_when_no_rows_return() {
        assert!(!background_processing_after_update(
            SearchUpdatePhase::Deferred,
            true
        ));
    }

    #[test]
    fn submenu_rejects_deferred_results_and_automatic_refreshes() {
        let state = SearchAsyncState {
            generation: 7,
            presentation: ResultsPresentation::Submenu,
            ..SearchAsyncState::default()
        };

        assert!(!accepts_search_update(&state, 7));
        assert!(!accepts_automatic_refresh(&state));
    }

    #[test]
    fn enter_waits_for_current_query_even_when_old_rows_are_visible() {
        let state = SearchAsyncState::default();
        assert!(super::search_results_pending(&state, true, true));
        let submenu = SearchAsyncState {
            presentation: super::ResultsPresentation::Submenu,
            ..Default::default()
        };
        assert!(!super::search_results_pending(&submenu, true, false));
    }

    #[test]
    fn active_search_accepts_only_its_current_generation() {
        let state = SearchAsyncState {
            generation: 7,
            ..SearchAsyncState::default()
        };

        assert!(accepts_search_update(&state, 7));
        assert!(!accepts_search_update(&state, 6));
        assert!(accepts_automatic_refresh(&state));
    }

    #[test]
    fn action_failures_render_as_status_results() {
        let item = action_failure_result("permission denied");

        assert_eq!(item.title, "Action failed: permission denied");
        assert!(matches!(item.action, Action::None));
        assert_eq!(item.source, "Status");
        assert!(item.subtitle.is_empty());
    }

    #[test]
    fn row_tooltip_preserves_hidden_result_details() {
        let item = ResultItem {
            prediction_key: None,
            title: "Firefox".to_string(),
            subtitle: "Web Browser".to_string(),
            source: "Applications",
            icon_name: "firefox".to_string(),
            score: 100,
            action: Action::None,
            ..Default::default()
        };

        assert_eq!(
            row_tooltip_text(&item).as_deref(),
            Some("Web Browser\nApplications")
        );
    }

    #[test]
    fn launcher_surface_reserves_room_for_the_css_shadow() {
        assert!(LAUNCHER_SURFACE_MARGIN_PX >= LAUNCHER_SHADOW_BLUR_PX);
        assert!(
            LAUNCHER_SURFACE_MARGIN_BOTTOM_PX
                >= LAUNCHER_SHADOW_BLUR_PX + LAUNCHER_SHADOW_Y_OFFSET_PX
        );
        assert!(fallback_css().contains("box-shadow: 0 18px 44px rgba(0, 0, 0, 0.32);"));
    }

    #[test]
    fn layer_shell_requires_wayland_and_protocol_support() {
        assert!(layer_shell_enabled(true, true));
        assert!(!layer_shell_enabled(false, true));
        assert!(!layer_shell_enabled(true, false));
        assert!(!layer_shell_enabled(false, false));
    }

    #[test]
    fn x11_session_ignores_stray_wayland_display_for_autotype() {
        assert!(!wayland_available_for_session(Some("x11"), true, false));
    }

    #[test]
    fn hyprland_session_uses_wayland_autotype_when_session_type_is_stale() {
        assert!(wayland_available_for_session(Some("x11"), true, true));
    }

    #[test]
    fn x11_session_prefers_x11_gdk_backend() {
        assert_eq!(
            super::gdk_backend_for_session(Some("x11"), true, true),
            Some("x11")
        );
    }

    #[test]
    fn wayland_session_prefers_wayland_gdk_backend() {
        assert_eq!(
            super::gdk_backend_for_session(Some("wayland"), true, true),
            Some("wayland")
        );
    }

    #[test]
    fn xwayland_hyprland_targets_use_the_x11_type_backend() {
        assert!(use_x11_type_backend(&WindowFocusTarget::Hyprland {
            address: "0xabc".to_string(),
            xwayland: true,
        }));
        assert!(!use_x11_type_backend(&WindowFocusTarget::Hyprland {
            address: "0xabc".to_string(),
            xwayland: false,
        }));
    }

    #[test]
    fn thunderbird_message_urls_open_with_thunderbird() {
        let config = EmailConfig {
            preferred_backend: EmailBackendPreference::Evolution,
            thunderbird_enabled: true,
            evolution_enabled: true,
            local_mail_enabled: true,
            ..EmailConfig::default()
        };

        assert_eq!(
            email_open_strategy("imap-message://imap://example.com/INBOX#123", &config),
            EmailOpenStrategy::ThunderbirdUrl
        );
        assert_eq!(
            email_open_strategy("mailto:robin@example.com", &config),
            EmailOpenStrategy::EvolutionUrl
        );
    }

    #[test]
    fn local_file_mail_prefers_the_selected_client() {
        let evolution_config = EmailConfig {
            preferred_backend: EmailBackendPreference::Evolution,
            thunderbird_enabled: true,
            evolution_enabled: true,
            local_mail_enabled: true,
            ..EmailConfig::default()
        };
        let thunderbird_config = EmailConfig {
            preferred_backend: EmailBackendPreference::Thunderbird,
            thunderbird_enabled: true,
            evolution_enabled: true,
            local_mail_enabled: true,
            ..EmailConfig::default()
        };

        assert!(matches!(
            email_open_strategy("file:///tmp/message.eml", &evolution_config),
            EmailOpenStrategy::EvolutionFile(_)
        ));
        assert!(matches!(
            email_open_strategy("file:///tmp/message.eml", &thunderbird_config),
            EmailOpenStrategy::ThunderbirdFile(_)
        ));
    }

    #[test]
    fn power_actions_confirm_session_ending_operations() {
        assert!(!power_requires_confirmation(PowerOperation::Lock));
        assert!(power_requires_confirmation(PowerOperation::Suspend));
        assert!(power_requires_confirmation(PowerOperation::Logout));
        assert!(power_requires_confirmation(PowerOperation::Reboot));
        assert!(power_requires_confirmation(PowerOperation::Shutdown));
    }

    #[test]
    fn power_confirmation_results_execute_native_power_actions() {
        let results = power_confirmation_results(PowerOperation::Shutdown);

        assert_eq!(results[0].title, "Confirm Shutdown");
        assert!(matches!(
            results[0].action,
            Action::Power {
                operation: PowerOperation::Shutdown,
                confirmed: true,
            }
        ));
        assert!(matches!(results[1].action, Action::ReturnToSearch));
    }

    #[test]
    fn desktop_control_operations_map_to_native_commands() {
        let media = desktop_control_commands(&DesktopControlOperation::MediaPlayPause);
        assert_eq!(media[0].program, "playerctl");
        assert_eq!(media[0].args, vec!["play-pause"]);

        let volume = desktop_control_commands(&DesktopControlOperation::VolumeUp);
        assert_eq!(volume[0].program, "wpctl");
        assert_eq!(
            volume[0].args,
            vec!["set-volume", "@DEFAULT_AUDIO_SINK@", "5%+"]
        );

        let bluetooth = desktop_control_commands(&DesktopControlOperation::BluetoothTogglePower);
        assert_eq!(bluetooth[0].program, "sh");
        assert!(bluetooth[0].args.join(" ").contains("bluetoothctl power"));

        let color = desktop_control_commands(&DesktopControlOperation::ColorPicker);
        assert_eq!(color[0].program, "hyprpicker");

        let tv = desktop_control_commands(&DesktopControlOperation::TvModeStart);
        assert_eq!(tv[0].program, "tv-mode");
        assert_eq!(tv[0].args, vec!["start"]);
        assert_eq!(color[0].args, vec!["-a"]);
    }

    #[test]
    fn inspected_password_results_include_metadata_specific_actions() {
        let credential = parse_credential(
            "github/work",
            "secret\nuser: robin\nurl: https://github.com\notpauth://totp/GitHub:robin?secret=ABC\nautotype: user :tab pass\n",
        )
        .expect("credential");

        let operations = inspected_password_results(&credential)
            .into_iter()
            .filter_map(|item| match item.action {
                Action::Password { operation, .. } => Some(operation),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert!(operations.contains(&PasswordOperation::OpenUrl));
        assert!(operations.contains(&PasswordOperation::CopyUrl));
        assert!(operations.contains(&PasswordOperation::CopyOtp));
        assert!(operations.contains(&PasswordOperation::TypeOtp));
        assert!(operations.contains(&PasswordOperation::CustomAutotype));
    }

    #[test]
    fn inspected_password_results_records_autotype_against_entry_prediction_key() {
        let credential =
            parse_credential("github/work", "secret\nuser: robin\n").expect("credential");

        let rows = inspected_password_results(&credential);

        assert_eq!(rows[0].title, "Autotype login: github/work");
        assert_eq!(rows[0].prediction_key.as_deref(), Some("pass:github/work"));
    }
}
