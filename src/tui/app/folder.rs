use super::{
    attach::{self, CloudStart},
    chrome::put_keys,
    input::{Out, TextInput},
    msg::Effect,
    route::ProjectRef,
};
use crate::{
    config::Dirs,
    links,
    tui::{
        theme::Theme,
        views::common::short_path,
        widgets::{card, ellipsize, put, str_width},
    },
};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Host,
    Mount,
}

pub struct FolderAsk {
    pub purpose: Purpose,
    pub project: ProjectRef,
    pub cwd: PathBuf,
    // the preset rows, each a label and the folder it stands for; a typed path always follows them
    pub choices: Vec<(String, PathBuf)>,
}

// `~` and `~/rest` expand to the home folder; anything else is taken as typed
pub fn expand(text: &str) -> PathBuf {
    let t = text.trim();
    match (t.strip_prefix("~/"), crate::config::abs_env("HOME")) {
        (Some(rest), Some(h)) => h.join(rest),
        (None, Some(h)) if t == "~" => h,
        _ => PathBuf::from(t),
    }
}

// a folder name for a mount, from the project name
fn mount_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c == '/' || crate::tui::view::is_hidden_char(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    if s.is_empty() || s.starts_with('-') || s.starts_with('.') {
        format!("_{s}")
    } else {
        s
    }
}

impl FolderAsk {
    // the presets for `project`: here (or a new folder here for a mount), then its linked and recent folders
    pub fn new(purpose: Purpose, project: ProjectRef, cwd: PathBuf, dirs: Option<&Dirs>) -> Self {
        let mut choices = match purpose {
            Purpose::Host => vec![("Use the current directory".to_owned(), cwd.clone())],
            Purpose::Mount => vec![(
                "A new folder here".to_owned(),
                cwd.join(mount_name(&project.name)),
            )],
        };
        if let Some(d) = dirs {
            let mine = |id: Option<&str>, name: &str| match (&project.id, id) {
                (Some(a), Some(b)) => a == b,
                _ => name == project.name,
            };
            for l in links::list(d).unwrap_or_default() {
                if mine(Some(&l.project_id), &l.project) {
                    choices.push(("Linked folder".to_owned(), l.path));
                }
            }
            for r in attach::load_recent(d) {
                if mine(r.id.as_deref(), &r.name) {
                    choices.push(("Recent folder".to_owned(), r.path));
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        choices.retain(|(_, p)| seen.insert(p.clone()));
        Self {
            purpose,
            project,
            cwd,
            choices,
        }
    }

    pub fn title(&self) -> String {
        let name = crate::tui::view::clean(&self.project.name, 40);
        match self.purpose {
            Purpose::Host => format!("Host {name} from which folder?"),
            Purpose::Mount => format!("Mount {name} where?"),
        }
    }

    fn resolve(&self, text: &str) -> PathBuf {
        let p = expand(text);
        if p.is_absolute() { p } else { self.cwd.join(p) }
    }

    // what starts the session from `root`: hosting reopens the project on that folder first, so every view follows it
    fn effect(&self, root: PathBuf) -> Effect {
        match self.purpose {
            Purpose::Host => Effect::All(vec![
                Effect::OpenProject(ProjectRef {
                    root: Some(root.clone()),
                    ..self.project.clone()
                }),
                Effect::StartCloud(CloudStart::Host {
                    root,
                    name: self.project.name.clone(),
                }),
            ]),
            Purpose::Mount => {
                let project = self
                    .project
                    .id
                    .clone()
                    .unwrap_or_else(|| self.project.name.clone());
                Effect::StartCloud(CloudStart::Join {
                    project,
                    mount: Some(root),
                })
            }
        }
    }

    // true when the folder already belongs to this project by a link
    fn linked_here(&self, p: &Path) -> bool {
        links::linked_project(p).is_some_and(|l| match &self.project.id {
            Some(id) => *id == l.project_id,
            None => l.project == self.project.name,
        })
    }
}

fn has_entries(p: &Path) -> bool {
    fs::read_dir(p).is_ok_and(|mut d| d.next().is_some())
}

// completes the last component fully (plus a slash) on a single match, else as far as all matches agree
pub fn complete(text: &str, cwd: &Path) -> Option<String> {
    let (head, prefix) = match text.rfind('/') {
        Some(i) => (&text[..=i], &text[i + 1..]),
        None => ("", text),
    };
    let base = if head.is_empty() {
        PathBuf::from(".")
    } else {
        expand(head)
    };
    let dir = if base.is_absolute() {
        base
    } else {
        cwd.join(base)
    };
    let mut names: Vec<String> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| fs::metadata(e.path()).is_ok_and(|m| m.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(prefix) && (prefix.starts_with('.') || !n.starts_with('.')))
        .collect();
    names.sort();
    let first = names.first()?;
    let done = if names.len() == 1 {
        format!("{first}/")
    } else {
        let mut common = first.clone();
        for n in &names[1..] {
            let same = common
                .chars()
                .zip(n.chars())
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| a.len_utf8())
                .sum();
            common.truncate(same);
        }
        common
    };
    let out = format!("{head}{done}");
    (out != text).then_some(out)
}

pub enum Step {
    Idle,
    Changed,
    Cancel,
    Done(Effect),
}

pub struct FolderPrompt {
    ask: FolderAsk,
    // a preset row, or `choices.len()` for the typed path
    sel: usize,
    input: TextInput,
    error: Option<String>,
    // a folder with files that is not this project's: the next enter on the same folder uses it anyway
    warned: Option<PathBuf>,
}

impl FolderPrompt {
    pub fn new(ask: FolderAsk) -> Self {
        Self {
            ask,
            sel: 0,
            input: TextInput::single(),
            error: None,
            warned: None,
        }
    }

    pub fn typing(&self) -> bool {
        self.sel == self.ask.choices.len()
    }

    pub fn title(&self) -> String {
        self.ask.title()
    }

    fn moved(&mut self) {
        self.error = None;
        self.warned = None;
    }

    // checks the folder; Some(effect) once it can be used
    fn pick(&mut self, p: PathBuf, preset: bool) -> Option<Effect> {
        self.error = None;
        // a mount's own new folder may not exist yet: proj creates it when it mounts
        let may_create =
            preset && self.ask.purpose == Purpose::Mount && p.parent().is_some_and(Path::is_dir);
        match fs::metadata(&p) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                self.error = Some("that is a file, pick a folder".into());
                return None;
            }
            Err(_) if may_create => return Some(self.ask.effect(p)),
            Err(_) => {
                self.error = Some(format!("no such folder: {}", short_path(&p, 48)));
                return None;
            }
        }
        if has_entries(&p) && !self.ask.linked_here(&p) && self.warned.as_ref() != Some(&p) {
            self.warned = Some(p);
            return None;
        }
        // the warning is answered once the folder is used
        self.warned = None;
        Some(self.ask.effect(p))
    }

    pub fn paste(&mut self, s: &str) -> bool {
        self.sel = self.ask.choices.len();
        self.moved();
        self.input.paste(s) == Out::Changed
    }

    pub fn key(&mut self, k: KeyEvent) -> Step {
        if k.kind == KeyEventKind::Release {
            return Step::Idle;
        }
        let repeat = k.kind == KeyEventKind::Repeat;
        let last = self.ask.choices.len();
        match k.code {
            KeyCode::Esc if !repeat => {
                if self.warned.take().is_some() {
                    return Step::Changed;
                }
                return Step::Cancel;
            }
            KeyCode::Up => {
                self.sel = self.sel.saturating_sub(1);
                self.moved();
                return Step::Changed;
            }
            KeyCode::Down => {
                self.sel = (self.sel + 1).min(last);
                self.moved();
                return Step::Changed;
            }
            KeyCode::Enter if repeat => return Step::Idle,
            KeyCode::Enter => {
                let (p, preset) = match self.ask.choices.get(self.sel) {
                    Some((_, p)) => (p.clone(), true),
                    None if self.input.text().trim().is_empty() => {
                        self.error = Some("type a folder".into());
                        return Step::Changed;
                    }
                    None => (self.ask.resolve(self.input.text()), false),
                };
                return match self.pick(p, preset) {
                    Some(e) => Step::Done(e),
                    None => Step::Changed,
                };
            }
            KeyCode::Tab if !self.typing() => {
                self.sel = last;
                self.moved();
                return Step::Changed;
            }
            KeyCode::Tab => {
                return match complete(self.input.text(), &self.ask.cwd) {
                    Some(t) => {
                        self.input.set_text(&t);
                        self.moved();
                        Step::Changed
                    }
                    None => Step::Idle,
                };
            }
            // typing on a preset row starts the path
            KeyCode::Char(_)
                if !self.typing()
                    && !k
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.sel = last;
                self.moved();
            }
            _ if !self.typing() => return Step::Idle,
            _ => {}
        }
        match self.input.key(k) {
            Out::Changed => {
                self.moved();
                Step::Changed
            }
            Out::Cancel => Step::Cancel,
            Out::Idle | Out::Submit => Step::Idle,
        }
    }

    // the card centred in `area`; returns the caret while a path is being typed
    pub fn draw(
        &mut self,
        f: &mut Frame,
        area: ratatui::layout::Rect,
        t: &Theme,
    ) -> Option<(u16, u16)> {
        let rows = self.ask.choices.len() as u16 + 1;
        let w = area.width.saturating_sub(4).clamp(40, 76);
        let inner = card(f, area, w, rows + 7, &self.title(), t);
        let buf = f.buffer_mut();
        let r = inner.right();
        let lw = self
            .ask
            .choices
            .iter()
            .map(|(l, _)| str_width(l))
            .chain([str_width("Type a path")])
            .max()
            .unwrap_or(0) as u16
            + 2;
        let mut cursor = None;
        for i in 0..usize::from(rows) {
            let y = inner.y + i as u16;
            if y >= inner.bottom() {
                break;
            }
            let on = i == self.sel;
            if on {
                for x in inner.x.saturating_sub(1)..r {
                    buf[(x, y)].set_style(t.sel);
                }
            }
            let mark = if on {
                crate::tui::ds::glyphs(t).arrow
            } else {
                " "
            };
            put(
                buf,
                inner.x.saturating_sub(1),
                y,
                mark,
                r,
                if on { t.sel.patch(t.accent) } else { t.dim },
            );
            let x = inner.x + 1;
            match self.ask.choices.get(i) {
                Some((label, p)) => {
                    put(
                        buf,
                        x,
                        y,
                        label,
                        r,
                        if on { t.sel.patch(t.bold) } else { t.text },
                    );
                    let room = usize::from(r.saturating_sub(x + lw));
                    put(
                        buf,
                        x + lw,
                        y,
                        &short_path(p, room),
                        r,
                        if on { t.sel.patch(t.soft) } else { t.dim },
                    );
                }
                None => {
                    put(
                        buf,
                        x,
                        y,
                        "Type a path",
                        r,
                        if on { t.sel.patch(t.bold) } else { t.text },
                    );
                    let field = ratatui::layout::Rect::new(x + lw, y, r.saturating_sub(x + lw), 1);
                    let c = self.input.draw(buf, field, t, on, "~/projects/site");
                    if on {
                        cursor = c;
                    }
                }
            }
        }
        let y = inner.y + rows + 1;
        let (line, st) = match (&self.error, &self.warned) {
            (Some(e), _) => (e.clone(), t.err),
            (None, Some(p)) => {
                let name = crate::tui::view::clean(&self.ask.project.name, 30);
                (
                    format!(
                        "{} has files and is not linked to {name}: enter again to use it",
                        short_path(p, 30)
                    ),
                    t.warn,
                )
            }
            (None, None) if self.typing() => ("tab completes the folder name".to_owned(), t.dim),
            (None, None) => (
                match self.ask.purpose {
                    Purpose::Host => {
                        "proj links the folder to the project and serves it".to_owned()
                    }
                    Purpose::Mount => {
                        "proj links the folder to the project and mounts it there".to_owned()
                    }
                },
                t.dim,
            ),
        };
        if y < inner.bottom() {
            put(
                buf,
                inner.x,
                y,
                &ellipsize(&line, usize::from(inner.width)),
                r,
                st,
            );
        }
        let keys: &[(&str, &str)] = if self.typing() {
            &[("enter", "use"), ("tab", "complete"), ("esc", "cancel")]
        } else {
            &[("enter", "use"), ("↑↓", "choose"), ("esc", "cancel")]
        };
        put_keys(buf, inner, inner.y + rows + 3, keys, t);
        cursor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;
    use ratatui::{Terminal, backend::TestBackend};

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("proj-folder-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn press(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn project() -> ProjectRef {
        ProjectRef {
            id: Some("p1".into()),
            name: "test-project".into(),
            root: None,
            mode: Some("relay".into()),
        }
    }

    fn type_text(p: &mut FolderPrompt, s: &str) {
        for c in s.chars() {
            p.key(press(KeyCode::Char(c)));
        }
    }

    #[test]
    fn the_card_asks_the_question_and_offers_here_first_then_a_typed_path() {
        let cwd = tmp("ask");
        let ask = FolderAsk::new(Purpose::Host, project(), cwd.clone(), None);
        assert_eq!(ask.title(), "Host test-project from which folder?");
        assert_eq!(
            ask.choices[0],
            ("Use the current directory".to_owned(), cwd.clone())
        );
        let mut p = FolderPrompt::new(ask);
        let t = Theme::new(Depth::True);
        let mut term = Terminal::new(TestBackend::new(90, 20)).unwrap();
        let mut cur = None;
        term.draw(|f| cur = p.draw(f, f.area(), &t)).unwrap();
        let b = term.backend().buffer();
        let text: String = (0..20)
            .map(|y| (0..90).map(|x| b[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        for want in [
            "Host test-project from which folder?",
            "Use the current directory",
            "Type a path",
            "esc cancel",
        ] {
            assert!(text.contains(want), "{want}:\n{text}");
        }
        assert!(cur.is_none(), "no caret until the path row is chosen");
        p.key(press(KeyCode::Down));
        term.draw(|f| cur = p.draw(f, f.area(), &t)).unwrap();
        assert!(cur.is_some(), "the typed path is a real input with a caret");
        let mount = FolderAsk::new(Purpose::Mount, project(), cwd.clone(), None);
        assert_eq!(mount.title(), "Mount test-project where?");
        assert_eq!(mount.choices[0].1, cwd.join("test-project"));
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn a_typed_path_must_be_an_existing_folder_and_tab_completes_it() {
        let cwd = tmp("typed");
        fs::create_dir_all(cwd.join("sites/alpha")).unwrap();
        fs::write(cwd.join("notes.txt"), "x").unwrap();
        let mut p = FolderPrompt::new(FolderAsk::new(Purpose::Host, project(), cwd.clone(), None));
        p.key(press(KeyCode::Tab));
        assert!(p.typing(), "tab on a preset moves to the typed path");
        assert!(matches!(p.key(press(KeyCode::Enter)), Step::Changed));
        assert_eq!(p.error.as_deref(), Some("type a folder"));
        type_text(&mut p, "nowhere");
        assert!(matches!(p.key(press(KeyCode::Enter)), Step::Changed));
        assert!(
            p.error
                .as_deref()
                .is_some_and(|e| e.starts_with("no such folder")),
            "{:?}",
            p.error
        );
        p.input.set_text("notes.txt");
        p.key(press(KeyCode::Enter));
        assert_eq!(p.error.as_deref(), Some("that is a file, pick a folder"));
        p.input.set_text("si");
        assert!(matches!(p.key(press(KeyCode::Tab)), Step::Changed));
        assert_eq!(p.input.text(), "sites/");
        p.key(press(KeyCode::Tab));
        assert_eq!(
            p.input.text(),
            "sites/alpha/",
            "a single match completes with a slash"
        );
        match p.key(press(KeyCode::Enter)) {
            Step::Done(Effect::All(list)) => {
                assert!(
                    matches!(&list[0], Effect::OpenProject(r) if r.root.as_deref() == Some(cwd.join("sites/alpha/").as_path()) && r.id.as_deref() == Some("p1"))
                );
                assert!(
                    matches!(&list[1], Effect::StartCloud(CloudStart::Host { root, name }) if root.ends_with("alpha") && name == "test-project")
                );
            }
            _ => panic!("an empty existing folder is used at once"),
        }
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn a_folder_with_files_warns_once_and_a_second_enter_starts_the_session() {
        let cwd = tmp("busy");
        fs::write(cwd.join("README.md"), "hi").unwrap();
        let mut p = FolderPrompt::new(FolderAsk::new(Purpose::Host, project(), cwd.clone(), None));
        assert!(
            matches!(p.key(press(KeyCode::Enter)), Step::Changed),
            "the first enter only warns"
        );
        assert_eq!(p.warned.as_deref(), Some(cwd.as_path()));
        assert!(
            matches!(p.key(press(KeyCode::Esc)), Step::Changed),
            "esc clears the warning before it cancels"
        );
        assert!(p.warned.is_none());
        p.key(press(KeyCode::Enter));
        assert!(matches!(
            p.key(press(KeyCode::Enter)),
            Step::Done(Effect::All(_))
        ));
        assert!(matches!(p.key(press(KeyCode::Esc)), Step::Cancel));
        let _ = fs::remove_dir_all(&cwd);
    }

    #[test]
    fn a_mount_may_create_its_own_new_folder_and_mounts_by_project_id() {
        let cwd = tmp("mount");
        let mut p = FolderPrompt::new(FolderAsk::new(Purpose::Mount, project(), cwd.clone(), None));
        match p.key(press(KeyCode::Enter)) {
            Step::Done(Effect::StartCloud(CloudStart::Join { project, mount })) => {
                assert_eq!(project, "p1");
                assert_eq!(mount, Some(cwd.join("test-project")));
            }
            _ => panic!("the new folder here needs no checks beyond its parent"),
        }
        assert_eq!(mount_name("a/b"), "a_b");
        assert_eq!(mount_name(".hidden"), "_.hidden");
        let _ = fs::remove_dir_all(&cwd);
    }
}
