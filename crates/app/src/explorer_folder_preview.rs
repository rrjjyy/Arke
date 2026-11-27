//! Select a folder cover from the folder's own images. The directory and thumbnails load off the UI thread.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use arke_core::Entry;
use arke_core::entry::EntryKind;
use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, FocusHandle, KeyBinding, SharedString, Task,
    Window, actions, anchored, deferred, div, img, point, prelude::*, px, uniform_list,
};
use rust_i18n::t;

use super::Explorer;
use crate::a11y::A11yExt as _;
use crate::media::{MediaKey, cover_candidate};
use crate::settings::SettingsStore;
use crate::theme::{self, UiFont as _};

actions!(explorer, [CloseFolderCover]);

const CONTEXT: &str = "FolderCoverPicker";
const PREVIEW_PX: u32 = 96;

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", CloseFolderCover, Some(CONTEXT))]);
}

pub(super) struct CoverPicker {
    path: PathBuf,
    focus: FocusHandle,
    entries: Option<Vec<Entry>>,
    _listing: Task<()>,
}

impl Explorer {
    pub(super) fn open_folder_cover(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fs = Arc::clone(&self.services.fs);
        let listing_path = path.clone();
        let listing = cx.background_spawn(async move {
            if !fs
                .stat(&listing_path)
                .is_ok_and(|entry| entry.kind == EntryKind::Dir)
            {
                return Vec::new();
            }
            let mut entries: Vec<_> = fs
                .read_dir(&listing_path)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(cover_candidate)
                .collect();
            entries.sort_unstable_by(|a, b| a.sort_key.cmp(&b.sort_key).then(a.name.cmp(&b.name)));
            entries
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.folder_cover_picker = Some(CoverPicker {
            path,
            focus,
            entries: None,
            _listing: cx.spawn(async move |this, cx| {
                let entries = listing.await;
                this.update(cx, |this, cx| {
                    if let Some(picker) = this.folder_cover_picker.as_mut() {
                        picker.entries = Some(entries);
                        cx.notify();
                    }
                })
                .ok();
            }),
        });
        cx.notify();
    }

    fn close_folder_cover(
        &mut self,
        _: &CloseFolderCover,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.folder_cover_picker.take().is_some() {
            self.media
                .update(cx, |media, _| media.want_picker(Vec::new()));
            window.focus(&self.list_focus, cx);
            cx.notify();
        }
    }

    fn set_folder_cover(
        &mut self,
        choice: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &self.folder_cover_picker else {
            return;
        };
        let path = crate::folder_views::folder_key(&picker.path);
        SettingsStore::global(cx).update(cx, |store, cx| {
            store.update(
                |settings| {
                    if let Some(name) = choice {
                        settings.folder_covers.insert(path, name);
                    } else {
                        settings.folder_covers.remove(&path);
                    }
                },
                cx,
            );
        });
        self.close_folder_cover(&CloseFolderCover, window, cx);
    }

    fn cover_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(picker) = &self.folder_cover_picker else {
            return Vec::new();
        };
        let Some(entries) = &picker.entries else {
            return Vec::new();
        };
        let items: Vec<_> = range
            .filter_map(|ix| entries.get(ix).map(|entry| (ix, entry)))
            .collect();
        let keys: Vec<_> = items
            .iter()
            .map(|(_, entry)| {
                MediaKey::cover_file(picker.path.join(&*entry.name), entry, PREVIEW_PX)
            })
            .collect();
        self.media
            .update(cx, |media, _| media.want_picker(keys.clone()));
        let media = self.media.read(cx);
        items
            .into_iter()
            .zip(keys)
            .map(|((ix, entry), key)| {
                let image = media.get(&key);
                let ready = image.is_some();
                let label: SharedString = entry.name.to_string().into();
                let name = Arc::clone(&entry.name);
                let size = theme::scaled_px(44.);
                div()
                    .id(("folder-cover", ix))
                    .a11y_button(label.clone())
                    .a11y_disabled(!ready)
                    .w_full()
                    .h(theme::scaled_px(56.))
                    .px(theme::s_8())
                    .flex()
                    .items_center()
                    .gap(theme::s_12())
                    .rounded(theme::r_4())
                    .when(ready, |row| {
                        row.cursor_pointer().hover(|style| style.bg(theme::wash()))
                    })
                    .child(
                        div()
                            .size(size)
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(image.map_or_else(
                                || super::view::entry_visual(entry, None, size, theme::s_24()),
                                |thumbnail| {
                                    img(thumbnail)
                                        .size(size)
                                        .rounded(theme::r_4())
                                        .object_fit(gpui::ObjectFit::Contain)
                                        .into_any_element()
                                },
                            )),
                    )
                    .child(div().min_w_0().truncate().child(label))
                    .when(ready, |row| {
                        row.on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.set_folder_cover(Some(name.to_string()), window, cx);
                        }))
                    })
                    .into_any_element()
            })
            .collect()
    }

    pub(super) fn render_folder_cover(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let picker = self.folder_cover_picker.as_ref()?;
        let viewport = window.viewport_size();
        let title: SharedString = t!("menu.folder_cover").into_owned().into();
        let options = match picker.entries.as_ref().map(Vec::len) {
            Some(n) if n > 0 => uniform_list(
                "folder-cover-options",
                n,
                cx.processor(|this, range, _, cx| this.cover_rows(range, cx)),
            )
            .flex_1()
            .into_any_element(),
            state => div()
                .flex_1()
                .text_color(theme::text_muted())
                .child(if state.is_none() {
                    t!("menu.loading").into_owned()
                } else {
                    t!("folder_cover.empty").into_owned()
                })
                .into_any_element(),
        };
        let dialog = div()
            .id("folder-cover-dialog")
            .a11y(gpui::Role::Dialog, title.clone())
            .key_context(CONTEXT)
            .track_focus(&picker.focus)
            .on_action(cx.listener(Self::close_folder_cover))
            .w(theme::scaled_px(480.).min(viewport.width - theme::s_16()))
            .h(theme::scaled_px(410.).min(viewport.height - theme::s_16()))
            .p(theme::s_16())
            .rounded(theme::r_12())
            .bg(theme::overlay())
            .shadow(theme::elev_3())
            .ui_font()
            .text_size(theme::fs_14())
            .text_color(theme::text())
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(theme::fs_15())
                    .font_weight(theme::FW_STRONG)
                    .child(title),
            )
            .child(options)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap(theme::s_8())
                    .child(
                        super::confirm::dialog_button(
                            "folder-cover-auto",
                            t!("folder_cover.auto").into_owned().into(),
                            false,
                            false,
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, window, cx| {
                                this.set_folder_cover(None, window, cx);
                            },
                        )),
                    )
                    .child(
                        super::confirm::dialog_button(
                            "folder-cover-cancel",
                            t!("confirm.cancel").into_owned().into(),
                            false,
                            false,
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, window, cx| {
                                this.close_folder_cover(&CloseFolderCover, window, cx);
                            },
                        )),
                    ),
            );
        Some(
            deferred(
                anchored().position(point(px(0.), px(0.))).child(
                    div()
                        .id("folder-cover-veil")
                        .occlude()
                        .w(viewport.width)
                        .h(viewport.height)
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(theme::veil())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.close_folder_cover(&CloseFolderCover, window, cx);
                        }))
                        .child(dialog),
                ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}
