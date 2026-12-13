use rune::{El, row, text};
#[cfg(not(target_arch = "wasm32"))]
use rune_kit::TextInput;
use rune_kit::{Button, ButtonVariant};

use crate::draft_versions::short_commit;
use crate::library::Entry;
use crate::library::overview::Overview;
use crate::live::Target;
use crate::ui::desk::{heading, surface};
use crate::ui::{Paint, Tone, banner, flag, tag};
use crate::{App, Selection};

pub(crate) fn section(entry: &Entry, overview: &Overview, app: &App, p: &Paint) -> El {
    let mut section = surface(p)
        .w_full()
        .padding(16.0)
        .gap(10.0)
        .key("draft-versions");
    let expanded = app.remote.library.versions_expanded;
    let available = matches!(&overview.draft, Ok(Some(remote)) if remote.git_url.is_some());
    section = section.child(
        row()
            .w_full()
            .center_y()
            .gap(8.0)
            .key("draft-versions-heading")
            .child(heading("Versions", p).grow(1.0))
            .children(available.then(|| {
                Button::new(if expanded { "Collapse" } else { "History" })
                    .variant(ButtonVariant::Ghost)
                    .on_press(|app: &mut App| app.toggle_draft_versions())
                    .build(p.k)
                    .key("draft-versions-toggle")
            })),
    );
    let remote = match &overview.draft {
        Ok(Some(remote)) if remote.git_url.is_some() => remote,
        Ok(_) => return section.child(note("Update controller to enable Git history.", p)),
        Err(error) => return section.child(banner(error, p)),
    };
    let branches = app
        .remote
        .library
        .timeline
        .history
        .as_ref()
        .and_then(|history| history.as_ref().ok())
        .map(|graph| &graph.branches)
        .filter(|_| expanded)
        .unwrap_or(&remote.branches);
    for branch in branches.iter().filter(|branch| {
        if expanded {
            branch.name == app.remote.library.timeline.branch
        } else {
            branch.is_default
        }
    }) {
        let target = Target::DraftBranch {
            id: entry.id.clone(),
            branch: branch.name.clone(),
        };
        let status = if branch.compiles {
            "Ready".to_string()
        } else {
            format!(
                "{} {}",
                branch.diagnostics,
                if branch.diagnostics == 1 {
                    "diagnostic"
                } else {
                    "diagnostics"
                }
            )
        };
        let mut line = row()
            .w_full()
            .center_y()
            .gap(10.0)
            .flex_wrap()
            .key(format!("draft-branch-row-{}", branch.name))
            .child(
                text(branch.name.clone())
                    .font(p.k.ty.ui)
                    .color(p.c.text_base),
            )
            .children((expanded && branch.is_default).then(|| tag("Default", p)))
            .children(expanded.then(|| note(short_commit(&branch.commit_oid), p)))
            .child(flag(
                &status,
                if branch.compiles {
                    Tone::Success
                } else {
                    Tone::Warning
                },
                None,
                p,
            ))
            .child(row().grow(1.0));
        if remote.retired_at.is_none()
            && remote.actions.contains(&crate::library::Permission::Launch)
        {
            line = line.child(
                Button::new(if branch.compiles {
                    "Launch"
                } else {
                    "Diagnostics"
                })
                .variant(ButtonVariant::Outline)
                .on_press(move |app: &mut App| app.open_launcher(target.clone()))
                .build(p.k)
                .key(format!("draft-branch-{}", branch.name)),
            );
        }
        section = section.child(line);
    }
    if !expanded && remote.branches.len() > 1 {
        section = section.child(
            note(format!("{} other branches", remote.branches.len() - 1), p)
                .key("draft-other-branches"),
        );
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let working = app
            .remote
            .working
            .as_ref()
            .filter(|working| working.draft == entry.id);
        let mut local = row()
            .w_full()
            .center_y()
            .gap(8.0)
            .flex_wrap()
            .key("draft-local-copy");
        if let Some(working) = working {
            let branch = working.branch.as_deref().unwrap_or("main");
            let head = remote.branches.iter().find(|entry| entry.name == branch);
            let state = if app.remote.working_edited {
                "Unsaved changes"
            } else if head.is_some_and(|head| Some(&head.commit_oid) == working.commit_oid.as_ref())
            {
                "Up to date"
            } else {
                "Revisions differ"
            };
            local = local
                .child(note(
                    if expanded {
                        format!("Local · {branch}")
                    } else {
                        "Local".to_string()
                    },
                    p,
                ))
                .child(flag(
                    state,
                    if app.remote.working_edited
                        || head.is_none_or(|head| {
                            Some(&head.commit_oid) != working.commit_oid.as_ref()
                        })
                    {
                        Tone::Warning
                    } else {
                        Tone::Success
                    },
                    None,
                    p,
                ))
                .child(row().grow(1.0));
            let path = working.dir.join("crucible.toml");
            local = local.child(
                Button::new("Open editor")
                    .variant(ButtonVariant::Ghost)
                    .on_press(move |app: &mut App| app.open_path_in_editor(&path, 1))
                    .build(p.k)
                    .key("overview-draft-editor"),
            );
            if entry.editable {
                local = local.child(
                    Button::new("Get latest")
                        .variant(ButtonVariant::Outline)
                        .disabled(app.remote.draft_busy || app.remote.working_edited)
                        .on_press(|app: &mut App| app.pull_draft())
                        .build(p.k)
                        .key("overview-draft-pull"),
                );
            }
            section = section.child(local);
        }
        if working.is_some() && entry.editable {
            section = section.child(
                row()
                    .w_full()
                    .center_y()
                    .gap(8.0)
                    .key("draft-save-row")
                    .child(
                        TextInput::new(&app.run.draft_commit_msg)
                            .placeholder("Commit message (optional)")
                            .on_edit(|app: &mut App| &mut app.run.draft_commit_msg)
                            .build(p.k)
                            .grow(1.0)
                            .key("overview-draft-message"),
                    )
                    .child(
                        Button::new(if app.remote.draft_busy {
                            "Syncing…"
                        } else {
                            "Commit & push"
                        })
                        .variant(ButtonVariant::Submit)
                        .disabled(app.remote.draft_busy)
                        .on_press(|app: &mut App| app.save_draft())
                        .build(p.k)
                        .key("overview-draft-save"),
                    ),
            );
        }
        if let Some(result) = &app.run.draft_note {
            section = section.child(
                match result {
                    Ok(message) => note(message, p),
                    Err(error) => banner(error, p),
                }
                .key("draft-sync-result"),
            );
        }
    }
    section = section.child(crate::ui::draft_remote::view(entry, remote, app, p));
    if expanded {
        section = section.child(crate::ui::draft_timeline::view(app, p));
        let id = entry.id.clone();
        section = section.child(
            Button::new("Compare saves")
                .variant(ButtonVariant::Ghost)
                .on_press(move |app: &mut App| {
                    app.select(Selection::playbook(&id));
                    app.show_pane(crate::workspace::PaneKind::History);
                })
                .build(p.k)
                .key("overview-draft-history"),
        );
    }
    section
}

fn note(value: impl Into<String>, p: &Paint) -> El {
    text(value.into())
        .font(p.k.ty.small)
        .color(p.c.text_muted)
        .wrap()
}
