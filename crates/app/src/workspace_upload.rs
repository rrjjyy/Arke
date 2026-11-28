//! The upload bar uses the normal Arke file view as the browser's file selector.

use super::*;

pub(super) enum Selection {
    Choosing(crate::win_upload::Target),
    Returning,
    Copied,
    Failed,
}

impl Workspace {
    pub(crate) fn begin_upload(
        &mut self,
        target: crate::win_upload::Target,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.upload_selection, Some(Selection::Returning)) {
            return;
        }
        self.upload_selection = Some(Selection::Choosing(target));
        cx.notify();
    }

    pub(super) fn upload_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !SettingsStore::global(cx).read(cx).settings.upload_picker {
            self.upload_selection = None;
            return None;
        }
        let (status, choose, dismiss) = match self.upload_selection.as_ref()? {
            Selection::Choosing(_) => {
                let count =
                    crate::win_upload::file_paths(self.active_view().read(cx).menu_targets()).len();
                (t!("upload.choose").into_owned(), count > 0, true)
            }
            Selection::Returning => (t!("upload.returning").into_owned(), false, false),
            Selection::Copied => (t!("upload.copied").into_owned(), false, true),
            Selection::Failed => (t!("upload.failed").into_owned(), false, true),
        };
        Some(
            div()
                .flex()
                .items_center()
                .flex_none()
                .gap(theme::s_8())
                .px(theme::s_16())
                .py(theme::s_8())
                .border_t_1()
                .border_color(theme::line())
                .bg(theme::surface())
                .child(div().flex_1().min_w_0().truncate().child(status))
                .when(choose, |bar| {
                    bar.child(super::update_page::button(
                        "upload-use-files",
                        t!("upload.use_files"),
                        true,
                        cx.listener(|this, _: &ClickEvent, _, cx| this.return_upload(cx)),
                    ))
                })
                .when(dismiss, |bar| {
                    bar.child(super::update_page::button(
                        "upload-dismiss",
                        t!("toast.close"),
                        false,
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            if let Some(Selection::Choosing(target)) = this.upload_selection.take()
                            {
                                crate::explorer::spawn_thread("upload-cancel", move || {
                                    target.bring_back()
                                });
                            }
                            cx.notify();
                        }),
                    ))
                })
                .into_any_element(),
        )
    }

    fn return_upload(&mut self, cx: &mut Context<Self>) {
        if !SettingsStore::global(cx).read(cx).settings.upload_picker {
            return;
        }
        let Some(Selection::Choosing(target)) = self.upload_selection else {
            return;
        };
        let paths = crate::win_upload::file_paths(self.active_view().read(cx).menu_targets());
        let Some(text) = crate::win_upload::dialog_text(&paths) else {
            self.upload_selection = Some(Selection::Failed);
            cx.notify();
            return;
        };
        self.upload_selection = Some(Selection::Returning);
        cx.notify();
        let shell = Arc::clone(&self.services.shell);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if target.fill(&text) {
                        target.bring_back();
                        return None;
                    }
                    if shell.set_clipboard_text(&text).is_ok() {
                        target.bring_back();
                        return Some(Selection::Copied);
                    }
                    Some(Selection::Failed)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if matches!(this.upload_selection, Some(Selection::Returning)) {
                    this.upload_selection = result;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}
