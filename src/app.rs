use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use cosmic::iced::advanced::text::{Ellipsize, EllipsizeHeightLimit};
use cosmic::iced::event::PlatformSpecific;
use cosmic::iced::event::wayland::{Event as WaylandEvent, LayerEvent, PopupEvent};
use cosmic::iced::keyboard::{Event as KeyboardEvent, Key, Modifiers, key::Named};
use cosmic::iced::platform_specific::runtime::wayland::layer_surface::SctkLayerSurfaceSettings;
use cosmic::iced::platform_specific::shell::commands::layer_surface::{
    KeyboardInteractivity, Layer, set_keyboard_interactivity,
};
use cosmic::iced::platform_specific::shell::wayland::commands::popup::destroy_popup;
use cosmic::iced::widget::scrollable::{AbsoluteOffset, scroll_to};
use cosmic::iced::{
    Alignment, Event as IcedEvent, Length, Limits, Subscription, Task, event, mouse, window,
    window::Id,
};
use cosmic::widget;
use cosmic::{Application, Element};
use futures::stream;

use crate::clipboard::{ClipCommand, ClipHandle};
use crate::history::{CaptureState, EntryKind, EntryMeta, Snapshot};

const POPUP_WIDTH: f32 = 360.0;
const LIST_ROW_HEIGHT: f32 = 36.0;
const LIST_GAP: f32 = 4.0;
const ROW_STRIDE: f32 = LIST_ROW_HEIGHT + LIST_GAP;
const MAX_VISIBLE_ROWS: usize = 6;
const REOPEN_GUARD: Duration = Duration::from_millis(400);

static LIST_ID: LazyLock<widget::Id> = LazyLock::new(|| widget::Id::new("clip-vault-list"));
static SEARCH_ID: LazyLock<widget::Id> = LazyLock::new(|| widget::Id::new("clip-vault-search"));

pub struct AppModel {
    core: cosmic::Core,
    clip: ClipHandle,
    snapshot: Arc<Snapshot>,
    popup: Option<Id>,
    keyboard_surface: Option<Id>,
    focused_surface: Option<Id>,
    pointer_inside_popup: bool,
    outside_close_armed: bool,
    dismissed_at: Option<Instant>,
    search: String,
    selected: Option<u64>,
    confirm_clear: bool,
    last_toggle: u64,
    thumbs: HashMap<u64, widget::image::Handle>,
}

#[derive(Debug, Clone)]
pub enum Message {
    TogglePopup,
    SurfaceOpened(Id),
    SurfaceClosed(Id),
    SurfaceFocused(Id),
    SurfaceUnfocused(Id),
    ArmOutsideClose(Id),
    CloseIfUnfocused(Id),
    PointerEntered(Id),
    PointerLeft(Id),
    Snapshot(Arc<Snapshot>),
    Search(String),
    Append(String),
    Backspace,
    MoveUp,
    MoveDown,
    Confirm,
    Use(u64),
    Delete(u64),
    Clear,
    TogglePrivate,
    ClosePopup,
}

impl Application for AppModel {
    type Executor = cosmic::executor::Default;
    type Flags = ClipHandle;
    type Message = Message;

    const APP_ID: &'static str = crate::APP_ID;

    fn core(&self) -> &cosmic::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::Core {
        &mut self.core
    }

    fn init(core: cosmic::Core, clip: Self::Flags) -> (Self, Task<cosmic::Action<Self::Message>>) {
        let snapshot = clip.snapshot();
        let mut model = Self {
            core,
            clip,
            snapshot,
            popup: None,
            keyboard_surface: None,
            focused_surface: None,
            pointer_inside_popup: false,
            outside_close_armed: false,
            dismissed_at: None,
            search: String::new(),
            selected: None,
            confirm_clear: false,
            last_toggle: 0,
            thumbs: HashMap::new(),
        };
        model.last_toggle = model.snapshot.toggle;
        model.sync_thumbs();
        (model, Task::none())
    }

    fn on_close_requested(&self, id: Id) -> Option<Message> {
        Some(Message::SurfaceClosed(id))
    }

    fn view(&self) -> Element<'_, Self::Message> {
        self.core
            .applet
            .icon_button("edit-paste-symbolic")
            .on_press(Message::TogglePopup)
            .into()
    }

    fn view_window(&self, _id: Id) -> Element<'_, Self::Message> {
        self.core
            .applet
            .popup_container(self.popup_content())
            .into()
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        Subscription::batch([snapshots(&self.clip), keys(), surfaces()])
    }

    fn update(&mut self, message: Self::Message) -> Task<cosmic::Action<Self::Message>> {
        if matches!(
            message,
            Message::Search(_)
                | Message::Append(_)
                | Message::Backspace
                | Message::MoveUp
                | Message::MoveDown
                | Message::Confirm
                | Message::Use(_)
                | Message::Delete(_)
                | Message::TogglePrivate
                | Message::TogglePopup
                | Message::ClosePopup
        ) {
            self.confirm_clear = false;
        }
        match message {
            Message::Snapshot(snapshot) => {
                let toggle_changed = snapshot.toggle != self.last_toggle;
                self.snapshot = snapshot;
                self.sync_thumbs();
                if toggle_changed {
                    self.last_toggle = self.snapshot.toggle;
                    return self.toggle_popup();
                }
                if self.popup.is_some() {
                    self.settle_selection();
                }
            }
            Message::Search(search) => {
                return self.set_search(search);
            }
            Message::Append(text) => {
                if self.popup.is_some() {
                    let mut query = self.search.clone();
                    query.push_str(&text);
                    return self.set_search(query);
                }
            }
            Message::Backspace => {
                if self.popup.is_some() {
                    let mut query = self.search.clone();
                    query.pop();
                    return self.set_search(query);
                }
            }
            Message::TogglePopup => return self.toggle_popup(),
            Message::SurfaceOpened(id) => return self.opened(id),
            Message::SurfaceClosed(id) => return self.closed(id),
            Message::SurfaceFocused(id) => return self.surface_focused(id),
            Message::SurfaceUnfocused(id) => return self.surface_unfocused(id),
            Message::ArmOutsideClose(id) => {
                if self.popup == Some(id) {
                    self.outside_close_armed = true;
                }
            }
            Message::CloseIfUnfocused(popup) => return self.close_if_unfocused(popup),
            Message::PointerEntered(id) => {
                if self.popup == Some(id) {
                    self.pointer_inside_popup = true;
                }
            }
            Message::PointerLeft(id) => {
                if self.popup == Some(id) {
                    self.pointer_inside_popup = false;
                }
            }
            Message::MoveUp => {
                if self.popup.is_some() {
                    return self.step(false);
                }
            }
            Message::MoveDown => {
                if self.popup.is_some() {
                    return self.step(true);
                }
            }
            Message::Confirm => {
                if self.popup.is_some()
                    && let Some(id) = self.selected
                {
                    self.clip.send(ClipCommand::Use(id));
                    return self.close_popup();
                }
            }
            Message::Use(id) => {
                self.clip.send(ClipCommand::Use(id));
                return self.close_popup();
            }
            Message::Delete(id) => {
                self.clip.send(ClipCommand::Delete(id));
            }
            Message::Clear => {
                if self.confirm_clear {
                    self.confirm_clear = false;
                    self.clip.send(ClipCommand::Clear);
                } else if !self.snapshot.entries.is_empty() {
                    self.confirm_clear = true;
                }
            }
            Message::TogglePrivate => {
                let paused = matches!(self.snapshot.capture, CaptureState::Paused);
                self.clip.send(ClipCommand::SetPrivate(!paused));
            }
            Message::ClosePopup => {
                if self.popup.is_some() {
                    return self.close_popup();
                }
            }
        }
        Task::none()
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}

impl AppModel {
    fn sync_thumbs(&mut self) {
        let entries = Arc::clone(&self.snapshot.entries);
        self.thumbs.retain(|id, _| {
            entries
                .iter()
                .any(|entry| entry.id == *id && entry.thumbnail.is_some())
        });
        for entry in entries.iter() {
            if let (Some(rgba), Some((width, height))) = (&entry.thumbnail, entry.thumbnail_size)
                && !self.thumbs.contains_key(&entry.id)
            {
                self.thumbs.insert(
                    entry.id,
                    widget::image::Handle::from_rgba(width, height, rgba.to_vec()),
                );
            }
        }
    }

    fn toggle_popup(&mut self) -> Task<cosmic::Action<Message>> {
        if self.popup.is_some() {
            return self.dismiss_popup();
        }

        if just_dismissed(self.dismissed_at.take(), Instant::now()) {
            return Task::none();
        }

        self.open_popup()
    }

    fn open_popup(&mut self) -> Task<cosmic::Action<Message>> {
        if self.popup.is_some() {
            return Task::none();
        }

        let Some(parent) = self.core.main_window_id() else {
            return Task::none();
        };
        let popup = Id::unique();
        self.popup = Some(popup);
        self.search.clear();
        self.selected = self.first_visible_id();
        self.confirm_clear = false;
        self.focused_surface = None;
        self.pointer_inside_popup = false;
        self.outside_close_armed = false;
        self.dismissed_at = None;

        cosmic::surface::surface_task(cosmic::surface::action::app_popup::<Self>(
            |_| cosmic::surface::action::LiveSettings::default(),
            move |app| {
                let mut settings = app
                    .core
                    .applet
                    .get_popup_settings(parent, popup, None, None, None);
                settings.grab = false;
                settings.positioner.size_limits = Limits::NONE
                    .min_width(POPUP_WIDTH)
                    .max_width(POPUP_WIDTH)
                    .min_height(120.0)
                    .max_height(620.0);
                settings
            },
            None,
        ))
    }

    fn opened(&mut self, id: Id) -> Task<cosmic::Action<Message>> {
        if self.popup != Some(id) {
            return Task::none();
        }

        let arm = cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Message::ArmOutsideClose(id)
        });

        Task::batch([self.capture_keyboard(), arm])
    }

    fn closed(&mut self, id: Id) -> Task<cosmic::Action<Message>> {
        if self.keyboard_surface == Some(id) {
            self.keyboard_surface = None;
            if self.focused_surface == Some(id) {
                self.focused_surface = None;
            }
            return Task::none();
        }
        if self.popup != Some(id) {
            return Task::none();
        }
        self.popup = None;
        self.selected = None;
        self.focused_surface = None;
        self.pointer_inside_popup = false;
        self.outside_close_armed = false;
        self.dismissed_at = Some(Instant::now());
        self.release_keyboard()
    }

    fn surface_focused(&mut self, id: Id) -> Task<cosmic::Action<Message>> {
        if self.popup == Some(id) {
            self.focused_surface = Some(id);
            return Task::none();
        }
        if self.keyboard_surface != Some(id) {
            return Task::none();
        }
        self.focused_surface = Some(id);
        set_keyboard_interactivity(id, KeyboardInteractivity::OnDemand)
    }

    fn surface_unfocused(&mut self, id: Id) -> Task<cosmic::Action<Message>> {
        if self.popup != Some(id) && self.keyboard_surface != Some(id) {
            return Task::none();
        }
        if self.focused_surface == Some(id) {
            self.focused_surface = None;
        }
        if self.outside_close_armed && !self.pointer_inside_popup {
            return self.dismiss_popup();
        }
        let Some(popup) = self.popup else {
            return Task::none();
        };
        cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Message::CloseIfUnfocused(popup)
        })
    }

    fn close_if_unfocused(&mut self, popup: Id) -> Task<cosmic::Action<Message>> {
        if self.popup != Some(popup) || self.focused_surface.is_some() {
            return Task::none();
        }
        self.dismiss_popup()
    }

    fn capture_keyboard(&mut self) -> Task<cosmic::Action<Message>> {
        if self.keyboard_surface.is_some() {
            return Task::none();
        }
        let id = Id::unique();
        self.keyboard_surface = Some(id);

        cosmic::surface::surface_task(cosmic::surface::action::app_layer_shell::<Self>(
            |_| cosmic::surface::action::LiveSettings::default(),
            move |_| SctkLayerSurfaceSettings {
                id,
                layer: Layer::Overlay,
                keyboard_interactivity: KeyboardInteractivity::Exclusive,
                input_zone: Some(Vec::new()),
                namespace: format!("{}.keyboard-focus", crate::APP_ID),
                size: Some((Some(1), Some(1))),
                exclusive_zone: -1,
                ..SctkLayerSurfaceSettings::default()
            },
            None,
        ))
    }

    fn release_keyboard(&mut self) -> Task<cosmic::Action<Message>> {
        let Some(id) = self.keyboard_surface.take() else {
            return Task::none();
        };
        if self.focused_surface == Some(id) {
            self.focused_surface = None;
        }
        cosmic::surface::surface_task(cosmic::surface::action::destroy_layer_shell(id))
    }

    fn dismiss_popup(&mut self) -> Task<cosmic::Action<Message>> {
        self.dismissed_at = Some(Instant::now());
        self.close_popup()
    }

    fn close_popup(&mut self) -> Task<cosmic::Action<Message>> {
        self.selected = None;
        self.confirm_clear = false;
        self.focused_surface = None;
        self.pointer_inside_popup = false;
        self.outside_close_armed = false;
        let popup = self.popup.take();
        let destroy = match popup {
            Some(popup) => destroy_popup(popup),
            None => Task::none(),
        };
        Task::batch([destroy, self.release_keyboard()])
    }

    fn set_search(&mut self, search: String) -> Task<cosmic::Action<Message>> {
        self.search = search;
        if self.popup.is_some() {
            self.settle_selection();
            return self.scroll_to_selected();
        }
        Task::none()
    }

    fn visible_ids(&self) -> Vec<u64> {
        let needle = self.search.trim().to_lowercase();
        self.snapshot
            .entries
            .iter()
            .filter(|entry| needle.is_empty() || entry.preview.to_lowercase().contains(&needle))
            .map(|entry| entry.id)
            .collect()
    }

    fn first_visible_id(&self) -> Option<u64> {
        self.visible_ids().first().copied()
    }

    fn settle_selection(&mut self) {
        let ids = self.visible_ids();
        if self.selected.is_none_or(|id| !ids.contains(&id)) {
            self.selected = ids.first().copied();
        }
    }

    fn step(&mut self, down: bool) -> Task<cosmic::Action<Message>> {
        let ids = self.visible_ids();
        if ids.is_empty() {
            self.selected = None;
            return Task::none();
        }

        let index = self
            .selected
            .and_then(|id| ids.iter().position(|other| *other == id));
        let next = match (index, down) {
            (Some(index), true) => (index + 1) % ids.len(),
            (Some(index), false) => (index + ids.len() - 1) % ids.len(),
            (None, true) => 0,
            (None, false) => ids.len() - 1,
        };
        self.selected = Some(ids[next]);
        self.scroll_to_index(next)
    }

    fn scroll_to_selected(&self) -> Task<cosmic::Action<Message>> {
        let ids = self.visible_ids();
        let Some(index) = self
            .selected
            .and_then(|id| ids.iter().position(|other| *other == id))
        else {
            return Task::none();
        };
        self.scroll_to_index(index)
    }

    fn scroll_to_index(&self, index: usize) -> Task<cosmic::Action<Message>> {
        let start = index.saturating_sub(MAX_VISIBLE_ROWS.saturating_sub(1));
        let offset = start as f32 * ROW_STRIDE;
        scroll_to::<cosmic::Action<Message>>(
            LIST_ID.clone(),
            AbsoluteOffset { x: 0.0, y: offset }.into(),
        )
    }

    fn popup_content(&self) -> Element<'_, Message> {
        let mut children: Vec<Element<'_, Message>> = Vec::new();

        children.push(
            widget::text_input("Search clipboard", self.search.as_str())
                .id(SEARCH_ID.clone())
                .on_input(Message::Search)
                .width(Length::Fill)
                .into(),
        );

        let paused = matches!(self.snapshot.capture, CaptureState::Paused);
        let available = !matches!(self.snapshot.capture, CaptureState::Unavailable(_));
        let status = if !available {
            "Clipboard unavailable"
        } else if paused {
            "Paused - not recording"
        } else {
            "Clears on exit"
        };

        let mut controls: Vec<Element<'_, Message>> = vec![
            widget::container(widget::text::caption(status))
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .into(),
        ];

        if available {
            controls.push(
                widget::button::standard(if paused { "Resume" } else { "Pause" })
                    .on_press(Message::TogglePrivate)
                    .height(Length::Fixed(30.0))
                    .padding([0, 12])
                    .into(),
            );
        }
        if !self.snapshot.entries.is_empty() {
            let clear = if self.confirm_clear {
                widget::button::destructive("Confirm")
            } else {
                widget::button::standard("Clear")
            };
            controls.push(
                clear
                    .on_press(Message::Clear)
                    .height(Length::Fixed(30.0))
                    .padding([0, 12])
                    .into(),
            );
        }
        children.push(
            widget::row::with_children(controls)
                .spacing(8)
                .align_y(Alignment::Center)
                .width(Length::Fill)
                .into(),
        );

        if let CaptureState::Unavailable(reason) = &self.snapshot.capture {
            children.push(widget::text::caption(reason.clone()).into());
        }

        children.push(widget::divider::horizontal::default().into());

        let needle = self.search.trim().to_lowercase();
        let entries: Vec<&EntryMeta> = self
            .snapshot
            .entries
            .iter()
            .filter(|entry| needle.is_empty() || entry.preview.to_lowercase().contains(&needle))
            .collect();

        if entries.is_empty() {
            children.push(
                widget::container(widget::text::body(if needle.is_empty() {
                    "No clipboard history yet"
                } else {
                    "No matches"
                }))
                .center_x(Length::Fill)
                .padding([24, 12])
                .into(),
            );
        } else {
            let rows: Vec<Element<'_, Message>> = entries
                .iter()
                .map(|entry| {
                    let label = widget::text::body(entry.preview.clone())
                        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)))
                        .width(Length::Fill);

                    let content: Element<'_, Message> = {
                        let leading: Element<'_, Message> = if entry.kind == EntryKind::Image {
                            if let Some(handle) = self.thumbs.get(&entry.id) {
                                widget::image(handle.clone())
                                    .width(Length::Fixed(24.0))
                                    .height(Length::Fixed(24.0))
                                    .border_radius(4.0)
                                    .into()
                            } else {
                                widget::icon::icon(
                                    widget::icon::from_name("image-x-generic-symbolic").handle(),
                                )
                                .size(18)
                                .into()
                            }
                        } else {
                            widget::icon::icon(
                                widget::icon::from_name("text-x-generic-symbolic").handle(),
                            )
                            .size(16)
                            .into()
                        };
                        widget::row::with_children(vec![
                            widget::container(leading)
                                .center(Length::Fixed(24.0))
                                .into(),
                            label.into(),
                        ])
                        .spacing(8)
                        .align_y(Alignment::Center)
                        .width(Length::Fill)
                        .into()
                    };

                    let content = widget::container(content)
                        .height(Length::Fixed(LIST_ROW_HEIGHT))
                        .width(Length::Fill)
                        .align_y(Alignment::Center);

                    let use_button = widget::button::custom(content)
                        .class(quiet_button())
                        .on_press(Message::Use(entry.id))
                        .padding([0, 8])
                        .height(Length::Fixed(LIST_ROW_HEIGHT))
                        .width(Length::Fill);

                    let delete_button =
                        widget::button::icon(widget::icon::from_name("edit-delete-symbolic"))
                            .on_press(Message::Delete(entry.id))
                            .padding(8);
                    let delete_button = widget::tooltip(
                        delete_button,
                        widget::text::caption("Delete"),
                        widget::tooltip::Position::Bottom,
                    );

                    let row =
                        widget::row::with_children(vec![use_button.into(), delete_button.into()])
                            .spacing(LIST_GAP as u16)
                            .align_y(Alignment::Center)
                            .width(Length::Fill);

                    let selected = self.selected == Some(entry.id);
                    widget::container(row)
                        .padding([0, 4])
                        .width(Length::Fill)
                        .class(if selected {
                            selected_row()
                        } else {
                            cosmic::theme::Container::Transparent
                        })
                        .into()
                })
                .collect();

            let visible = entries.len().min(MAX_VISIBLE_ROWS);
            let list_height =
                visible as f32 * LIST_ROW_HEIGHT + visible.saturating_sub(1) as f32 * LIST_GAP;

            let list = widget::row::with_children(vec![
                widget::column::with_children(rows)
                    .spacing(LIST_GAP)
                    .width(Length::Fill)
                    .into(),
                widget::space::horizontal().width(12.0).into(),
            ])
            .width(Length::Fill);

            children.push(
                widget::scrollable(list)
                    .id(LIST_ID.clone())
                    .height(Length::Fixed(list_height))
                    .width(Length::Fill)
                    .into(),
            );
        }

        children.push(
            widget::container(widget::text::caption(
                "Up/Down navigate  -  Enter copy  -  Esc close",
            ))
            .center_x(Length::Fill)
            .into(),
        );

        widget::container(
            widget::column::with_children(children)
                .spacing(10)
                .padding(12)
                .width(Length::Fill),
        )
        .width(Length::Fixed(POPUP_WIDTH))
        .into()
    }
}

#[derive(Clone)]
struct SnapshotSource(ClipHandle);

impl Hash for SnapshotSource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        "clip-vault-snapshots".hash(state);
    }
}

fn snapshots(handle: &ClipHandle) -> Subscription<Message> {
    Subscription::run_with(SnapshotSource(handle.clone()), |SnapshotSource(handle)| {
        stream::unfold(
            (handle.subscribe(), true),
            |(mut receiver, first)| async move {
                if !first && receiver.changed().await.is_err() {
                    return None;
                }
                let snapshot = Arc::clone(&receiver.borrow_and_update());
                Some((Message::Snapshot(snapshot), (receiver, false)))
            },
        )
    })
}

fn keys() -> Subscription<Message> {
    event::listen_with(|event, status, _id| match event {
        IcedEvent::Keyboard(KeyboardEvent::KeyPressed {
            key,
            modifiers,
            text,
            ..
        }) => match key {
            Key::Named(Named::ArrowUp) => Some(Message::MoveUp),
            Key::Named(Named::ArrowDown) => Some(Message::MoveDown),
            Key::Named(Named::Enter) => Some(Message::Confirm),
            Key::Named(Named::Escape) => Some(Message::ClosePopup),
            Key::Named(Named::Backspace) if status != event::Status::Captured => {
                Some(Message::Backspace)
            }
            _ if status != event::Status::Captured
                && (modifiers.is_empty() || modifiers == Modifiers::SHIFT) =>
            {
                typed(text.as_deref())
            }
            _ => None,
        },
        _ => None,
    })
}

fn typed(text: Option<&str>) -> Option<Message> {
    let text = text?;
    (!text.is_empty() && !text.chars().any(char::is_control))
        .then(|| Message::Append(text.to_owned()))
}

fn surfaces() -> Subscription<Message> {
    event::listen_with(|event, _status, id| match event {
        IcedEvent::Window(window::Event::Opened { .. }) => Some(Message::SurfaceOpened(id)),
        IcedEvent::PlatformSpecific(PlatformSpecific::Wayland(
            WaylandEvent::Layer(LayerEvent::Focused, _, id)
            | WaylandEvent::Popup(PopupEvent::Focused, _, id),
        )) => Some(Message::SurfaceFocused(id)),
        IcedEvent::PlatformSpecific(PlatformSpecific::Wayland(
            WaylandEvent::Layer(LayerEvent::Unfocused, _, id)
            | WaylandEvent::Popup(PopupEvent::Unfocused, _, id),
        )) => Some(Message::SurfaceUnfocused(id)),
        IcedEvent::Mouse(mouse::Event::CursorEntered) => Some(Message::PointerEntered(id)),
        IcedEvent::Mouse(mouse::Event::CursorLeft) => Some(Message::PointerLeft(id)),
        _ => None,
    })
}

fn just_dismissed(dismissed_at: Option<Instant>, now: Instant) -> bool {
    dismissed_at.is_some_and(|at| now.duration_since(at) < REOPEN_GUARD)
}

fn quiet_button() -> cosmic::theme::Button {
    fn plain(_: bool, _: &cosmic::Theme) -> widget::button::Style {
        widget::button::Style::new()
    }

    cosmic::theme::Button::Custom {
        active: Box::new(plain),
        disabled: Box::new(|theme| plain(false, theme)),
        hovered: Box::new(plain),
        pressed: Box::new(plain),
    }
}

fn selected_row() -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(|theme: &cosmic::Theme| {
        let background = theme.cosmic().background(theme.transparent).component.hover;
        widget::container::Style {
            background: Some(cosmic::iced::Color::from(background).into()),
            border: cosmic::iced::Border {
                radius: theme.cosmic().corner_radii.radius_xs.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    })
}
