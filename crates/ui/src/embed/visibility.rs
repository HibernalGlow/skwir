//! Host visibility is per embedded window. The shared app may still have
//! other visible shells, file operations and dialogs to service.
use super::*;

pub(super) fn set_panes_visible(app: &App, id: WindowId, visible: bool, cx: &mut gpui::App) {
    let mut opens = Vec::new();
    let mut retired = Vec::new();
    {
        let mut ws = app.workspace.write();
        let ids: Vec<_> = ws
            .panes()
            .iter()
            .map(|p| p.id)
            .filter(|&pane| ws.window_of(pane) == Some(id))
            .collect();
        for pane in ids {
            let Some(pane) = ws.pane_mut(pane) else {
                continue;
            };
            opens.extend(pane.open.iter().cloned());
            if !visible {
                retired.extend(pane.take_background_searches());
            }
        }
    }
    for open in opens {
        open.set_host_visible(visible);
    }
    if !retired.is_empty() {
        cx.background_executor()
            .spawn(async move { drop(retired) })
            .detach();
    }
}

impl EmbeddedHandle {
    pub fn is_suspended(&self, cx: &gpui::App) -> bool {
        super::suspended(self.window_id, cx)
    }

    /// Hide without unmounting the shell, moving the cursor or clearing
    /// navigation. Only a walk interrupted by this transition resumes.
    pub fn set_suspended(&self, suspended: bool, window: &mut Window, cx: &mut gpui::App) {
        if self.is_suspended(cx) == suspended {
            return;
        }
        let hidden = &mut cx.global_mut::<EmbeddedViews>().suspended;
        if suspended {
            hidden.insert(self.window_id, None);
        } else if let Some(Some(next)) = hidden.remove(&self.window_id) {
            self.navigate(next, window, cx);
        }
        set_panes_visible(&self.app, self.window_id, !suspended, cx);
        self.shell.update(cx, |shell, cx| {
            shell.media_shown(!suspended && window.is_visible());
            if suspended {
                shell.app.thumbnails.forget_asker(shell.thumb_asker());
                for image in shell.thumbs.drain_images() {
                    cx.drop_image(image, Some(window));
                }
                crate::icons::let_go(shell.icons.let_go_of_all_apart(), window, cx);
                shell.release_hidden_previews(window, cx);
            } else {
                shell
                    .app
                    .thumbnails
                    .wake_asker_with(shell.thumb_asker(), Some(shell.waker()));
                cx.notify();
                self.app.wake();
            }
        });
    }
}

// A native component may be removed without a detach callback. GPUI also
// queues drops for a window currently borrowed by its host.
pub(super) fn released(entity: gpui::EntityId, shell: &mut Shell, cx: &mut gpui::App) {
    for image in shell.thumbs.drain_images() {
        cx.drop_image(image, None);
    }
    if !cx.has_global::<EmbeddedViews>() {
        return;
    }
    let id = shell.window_id;
    let shared = cx.global_mut::<EmbeddedViews>();
    let before = shared.views.len();
    shared.views.retain(|v| v.2.entity_id() != entity);
    if before == shared.views.len() || shared.views.iter().any(|v| v.0 == id) {
        return;
    }
    shared.suspended.remove(&id);
    let another = !shared.views.is_empty();
    shell.app.thumbnails.forget_asker(shell.thumb_asker());
    set_panes_visible(&shell.app, id, false, cx);
    if another {
        let _ = shell.app.close_window(id);
    }
}
