//! Settings › General › Backup: everything set up in Nimbra, exported to one file and
//! imported from it (`nimbra_core::backup`). The engine keeps the settings and checks a
//! file to import; the Mac app adds what only it keeps (shortcuts, swipe actions and the
//! app icon) under `app`, and checks those itself.

use super::*;
use nimbra_core::backup::{self, Backup, Plan};

/// A file picked to import, read and checked, waiting for the dialog's answer.
pub(super) struct Import {
    backup: Backup,
    plan: Plan,
    /// The file's name, as the dialog quotes it.
    name: String,
}

const SHORTCUTS: &str = "shortcuts";
const SWIPES: &str = "swipes";
const APP_ICON: &str = "app_icon";

impl Nimbra {
    /// This Mac's backup file, as bytes.
    fn backup_file(&self) -> anyhow::Result<Vec<u8>> {
        let mut app = std::collections::BTreeMap::new();
        app.insert(
            SHORTCUTS.to_string(),
            serde_json::to_value(crate::shortcuts::current())?,
        );
        app.insert(SWIPES.to_string(), serde_json::to_value(self.swipes)?);
        app.insert(APP_ICON.to_string(), crate::app_icon::current().into());
        backup::export(&self.settings, app)
    }

    /// Puts a backup in place, and in effect at once.
    fn import_backup(&mut self, backup: &Backup, cx: &mut Context<Self>) {
        let mut next = self.settings.clone();
        backup.apply(&mut next);
        // Those that do more than keep a value go through their own setters first.
        self.set_theme(next.theme, cx);
        self.set_theme_colors(next.theme_colors, cx);
        self.set_interface_zoom(next.interface_zoom, cx);
        self.set_text_size(next.reader_text, cx);
        self.set_keep_mail(next.keep_mail, cx);
        self.set_avatar_sources(next.avatar_sources.clone(), cx);
        self.settings = next;
        self.save_settings(cx);
        // Accounts the file added are signed out. With none shown before (a new computer),
        // the default one comes up, on its Sign in.
        if !self
            .settings
            .accounts
            .iter()
            .any(|a| a.id == self.account_id)
            && let Some(id) = self.settings.default_account().map(str::to_string)
        {
            self.reset_account(id, cx);
            self.connect(false, cx);
        }
        // The Mac app's own part, each checked as its own file is when read.
        if let Some(overrides) = backup
            .app
            .get(SHORTCUTS)
            .and_then(|keys| serde_json::to_vec(keys).ok())
            .and_then(|bytes| crate::shortcuts::parse(&bytes))
        {
            crate::shortcuts::set_current(overrides);
            cx.background_spawn(async { crate::shortcuts::save() })
                .detach();
            crate::apply_shortcuts(cx);
        }
        if let Some(swipes) = backup
            .app
            .get(SWIPES)
            .and_then(|swipes| serde_json::from_value(swipes.clone()).ok())
        {
            self.set_swipes(swipes, cx);
        }
        if let Some(icon) = backup.app.get(APP_ICON).and_then(|icon| icon.as_str()) {
            crate::app_icon::choose(icon);
        }
        cx.refresh_windows();
        cx.notify();
    }
}

impl SettingsWindow {
    /// The Backup group: Export… and Import…, and what the last one did.
    pub(super) fn backup_settings(&mut self, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let detail = self
            .backup_note
            .clone()
            .unwrap_or_else(|| t!("settings-backup-detail"));
        let buttons = div()
            .flex()
            .gap(dp(8.))
            .child(
                button(
                    t,
                    ButtonKind::Secondary,
                    &t!("settings-backup-export"),
                    None,
                )
                .id("backup-export")
                .stop(self.stops.get("backup-export", cx), t)
                .press_soft()
                .on_click(cx.listener(|this, _, _, cx| this.export_settings(cx))),
            )
            .child(
                button(
                    t,
                    ButtonKind::Secondary,
                    &t!("settings-backup-import"),
                    None,
                )
                .id("backup-import")
                .stop(self.stops.get("backup-import", cx), t)
                .press_soft()
                .on_click(cx.listener(|this, _, _, cx| this.pick_import(cx))),
            );
        group(
            t,
            Some(&t!("settings-backup")),
            vec![stacked_row(
                t,
                &t!("settings-backup-title"),
                &detail,
                buttons,
            )],
        )
    }

    fn note(&mut self, note: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.backup_note = Some(note.into());
        cx.notify();
    }

    /// Export…: the system's Save dialog, then the file.
    fn export_settings(&mut self, cx: &mut Context<Self>) {
        let bytes = match self.owner.read(cx).backup_file() {
            Ok(bytes) => bytes,
            Err(error) => {
                self.note(
                    t!("settings-backup-not-made", error = error.to_string()),
                    cx,
                );
                return;
            }
        };
        let dir = crate::folders::downloads()
            .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))
            .unwrap_or_default();
        let asked = cx.prompt_for_new_path(&dir, Some(backup::FILE_NAME));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = asked.await else {
                return;
            };
            let name = file_name(&path);
            let written = cx
                .background_executor()
                .spawn(async move { std::fs::write(&path, bytes) })
                .await;
            this.update(cx, |this, cx| match written {
                Ok(()) => this.note(t!("settings-backup-saved", name = &name), cx),
                Err(error) => this.note(
                    t!(
                        "settings-backup-not-saved",
                        name = &name,
                        error = error.to_string()
                    ),
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    /// Import…: the system's Open dialog, then the file read and checked, then the dialog.
    fn pick_import(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t!("settings-backup-import-prompt")),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let name = file_name(&path);
            let read = cx
                .background_executor()
                .spawn(async move { read_backup(&path) })
                .await;
            this.update(cx, |this, cx| match read {
                Ok(backup) => {
                    let plan = backup.plan(&this.owner.read(cx).settings);
                    this.confirm_import = Some(Import { backup, plan, name });
                    this.dialog_return = Some(this.stops.handle("backup-import", cx));
                    this.pending_focus = Some(this.dialog_focus.clone());
                    this.backup_note = None;
                    cx.notify();
                }
                Err(why) => this.note(why, cx),
            })
            .ok();
        })
        .detach();
    }

    fn cancel_import(&mut self, cx: &mut Context<Self>) {
        self.confirm_import = None;
        self.dialog_closed();
        cx.notify();
    }

    fn confirm_import(&mut self, cx: &mut Context<Self>) {
        let Some(import) = self.confirm_import.take() else {
            return;
        };
        self.dialog_closed();
        self.owner
            .update(cx, |n, cx| n.import_backup(&import.backup, cx));
        // The fields fill from the settings only for another signature or account: the
        // restored ones, under the same ids, would show the old text and be saved over.
        self.sig_loaded = None;
        self.sig_source = None;
        self.sig_name_for = None;
        self.own_name_for = None;
        self.nickname_for = None;
        let mut note = match import.plan.missing.as_slice() {
            [] => t!("settings-backup-imported", name = &import.name),
            [one] => t!(
                "settings-backup-imported-missing",
                name = &import.name,
                accounts = one,
                n = 1
            ),
            more => t!(
                "settings-backup-imported-missing",
                name = &import.name,
                accounts = listed(more),
                n = more.len()
            ),
        }
        .to_string();
        if !import.plan.added.is_empty() {
            note.push(' ');
            note.push_str(&t!(
                "settings-backup-imported-added",
                accounts = listed(&import.plan.added)
            ));
        }
        self.note(note, cx);
    }

    /// "Replace your settings?": what the file brings, Cancel and Replace.
    pub(super) fn import_dialog(&self, t: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let import = self.confirm_import.as_ref()?;
        let mut detail = match import.plan.accounts.as_slice() {
            [] => t!("settings-backup-replace-detail", name = &import.name).to_string(),
            accounts => t!(
                "settings-backup-replace-detail-accounts",
                name = &import.name,
                accounts = listed(accounts)
            )
            .to_string(),
        };
        let missing = match import.plan.missing.as_slice() {
            [] => None,
            [one] => Some(t!("settings-backup-replace-missing", accounts = one, n = 1)),
            more => Some(t!(
                "settings-backup-replace-missing",
                accounts = listed(more),
                n = more.len()
            )),
        };
        if let Some(missing) = missing {
            detail.push(' ');
            detail.push_str(&missing);
        }
        if !import.plan.added.is_empty() {
            detail.push(' ');
            detail.push_str(&t!(
                "settings-backup-replace-added",
                accounts = listed(&import.plan.added)
            ));
        }
        let replace = div()
            .id("confirm-import")
            .flex()
            .flex_none()
            .items_center()
            .px(dp(14.))
            .py(dp(6.))
            .rounded(dp(9.))
            .bg(t.rose)
            .text_color(gpui::white())
            .font_weight(FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(|s| s.opacity(0.9))
            .child(t!("settings-backup-replace"))
            .on_click(cx.listener(|this, _, _, cx| this.confirm_import(cx)));
        Some(
            div()
                .id("import-dialog-scrim")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(t.scrim)
                .occlude()
                .track_focus(&self.dialog_focus)
                // Escape is the app's Dismiss (bound before the keys get here): the dialog
                // takes it first, being deeper than the window's own.
                .on_action(cx.listener(|this, _: &Dismiss, _, cx| this.cancel_import(cx)))
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    match event.keystroke.key.as_str() {
                        // Return does the button with the focus: Cancel, or the other.
                        "enter" if this.dialog_buttons[0].is_focused(window) => {
                            this.cancel_import(cx)
                        }
                        "enter" => this.confirm_import(cx),
                        _ => {}
                    }
                }))
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.cancel_import(cx)),
                )
                .child(
                    div()
                        .id("import-dialog")
                        .w(dp(400.))
                        .flex()
                        .flex_col()
                        .gap(dp(10.))
                        .p(dp(24.))
                        .rounded(dp(16.))
                        .bg(t.raised)
                        .border_1()
                        .border_color(t.border_strong)
                        .shadow(vec![shadow(
                            c(0x000000, if t.dark { 0.6 } else { 0.2 }),
                            24.,
                            60.,
                            -10.,
                        )])
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .text_size(dp(15.))
                                .line_height(dp(20.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(t!("settings-backup-replace-title")),
                        )
                        .child(div().text_color(t.text2).child(detail))
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(dp(8.))
                                .pt(dp(10.))
                                .child(
                                    button(t, ButtonKind::Secondary, &t!("settings-cancel"), None)
                                        .id("cancel-import")
                                        .map(|b| self.dialog_button(b, 0, t))
                                        .press_soft()
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.cancel_import(cx)),
                                        ),
                                )
                                .child(self.dialog_button(replace, 1, t)),
                        ),
                )
                .into_any_element(),
        )
    }
}

/// Addresses as a sentence lists them: "a", "a and b", "a, b and c".
fn listed(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => {
            let rest = rest.join(t!("settings-backup-list-separator").as_ref());
            t!("settings-backup-list", rest = rest, last = last).to_string()
        }
    }
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| backup::FILE_NAME.to_string())
}

/// The backup in a file, read no further than a backup can be long.
fn read_backup(path: &std::path::Path) -> Result<Backup, String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path)
        .map_err(|error| t!("settings-backup-not-opened", error = error.to_string()).to_string())?;
    let mut bytes = Vec::new();
    file.take(backup::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| t!("settings-backup-not-read", error = error.to_string()).to_string())?;
    Backup::read(&bytes).map_err(|why| why.to_string())
}

#[cfg(test)]
mod tests {
    use super::listed;

    #[test]
    fn addresses_read_as_a_sentence() {
        let list =
            |items: &[&str]| listed(&items.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(list(&["a@x.example"]), "a@x.example");
        assert_eq!(
            list(&["a@x.example", "b@x.example"]),
            "a@x.example and b@x.example"
        );
        assert_eq!(list(&["a", "b", "c"]), "a, b and c");
    }
}
