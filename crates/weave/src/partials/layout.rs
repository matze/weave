use maud::{DOCTYPE, Html, html};

use crate::partials;
use crate::{Notebook, assets};

/// Render the main page layout.
///
/// When `show_note` is true the body carries `data-note`, which hides the
/// sidebar on mobile. The shell uses a CSS grid so that focus mode can slide
/// the chrome out without reflowing the note column.
///
/// When `login_disabled` is true there is no session to sign in to or out of,
/// so the sign-in and sign-out buttons are omitted.
pub(crate) fn layout(
    authenticated: bool,
    login_disabled: bool,
    notebook: Notebook,
    content: Html,
    show_note: bool,
) -> Html {
    let notebook = notebook.lock().unwrap();
    let notes = notebook.all_notes((!authenticated).then_some("public"));
    let content = content.into_string();

    html! {
        (DOCTYPE)
        html lang="en" {
            (partials::head::head())

            body data-note?[show_note] {
              div class="shell" {
                header class="topbar" {
                    a class="brand" href="/" { "weave" }

                    div class="topbar-mid" {
                        div class="search" {
                            span class="search-icon" { (assets::icons::search()) }
                            input #filter-input type="search"
                                name="query"
                                placeholder="Search notes by title, tag, body..."
                                autocomplete="off"
                                hx-post="/f/search"
                                hx-trigger="input changed delay:300ms, keyup[key=='Enter'], notes-updated from:body"
                                hx-target="#search-list"
                                hx-swap="innerHTML"
                                {}
                            span class="search-kbd" { "/" }
                            button type="button" class="search-clear" #search-clear
                                aria-label="Close search" title="Close search" {
                                (assets::icons::x())
                            }
                        }
                    }

                    div class="actions" {
                        div class="segctl" #mode-segctl {
                            button type="button" #mode-read class="is-on" data-mode="read"
                                title="Read (V)" aria-label="Read" {
                                (assets::icons::eye()) span { "Read" }
                            }
                            button type="button" #mode-edit data-mode="edit"
                                title="Edit (E)" aria-label="Edit" {
                                (assets::icons::pencil()) span { "Edit" }
                            }
                        }
                        @if authenticated {
                            button type="button" class="tb-btn" #new-note
                                title="New note (N)" aria-label="New note"
                                hx-post="/note"
                                hx-swap="none" {
                                (assets::icons::plus())
                            }
                        }
                        button type="button" class="tb-btn" #theme-toggle
                            title="Toggle theme (D)" aria-label="Toggle theme" {
                            (assets::icons::moon())
                        }
                        @if !login_disabled {
                            @if authenticated {
                                a href="/logout" class="tb-btn" aria-label="Sign out" title="Sign out" {
                                    (assets::icons::sign_out())
                                }
                            } @else {
                                a href="/login" class="tb-btn" aria-label="Sign in" title="Sign in" {
                                    (assets::icons::sign_in())
                                }
                            }
                        }
                    }
                }

                div class="body-grid" {
                    aside class="sidebar" {
                        div id="search-list" class="note-list" {
                            (partials::note_list::note_list(notes))
                        }
                    }

                    main class="main" id="note-content" {
                        @if content.is_empty() {
                            (welcome(authenticated))
                        } @else {
                            (Html::from_already_escaped(content))
                        }
                    }
                }

              }

                script src="/htmx.2.0.11.min.js" integrity="sha384-2OatzQy1H+Zd/IIrjr1TcuDGqLXeHhbooAyJY1KdQMKnr4LZ22k31GBLdYKHmVjg" {}
                script src="/app.js" {}
            }
        }
    }
}

fn welcome(authenticated: bool) -> Html {
    html! {
        div class="welcome" {
            p class="welcome-tip" {
                "Press "
                span class="kbd" { "/" }
                " to search, "
                span class="kbd" { "J" }
                "/"
                span class="kbd" { "K" }
                " to navigate"
                @if authenticated {
                    ", "
                    span class="kbd" { "N" }
                    " for a new note"
                }
                ", "
                span class="kbd" { "D" }
                " to toggle theme."
            }
        }
    }
}
