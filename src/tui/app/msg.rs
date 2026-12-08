use super::{
    closing::Report,
    cloud::{CloudReq, CloudResp},
    route::{ProjectRef, Route, Scope, StartReq},
    settings::Settings,
};
use crate::{
    git::{
        GitReq, GitResp,
        forge::{ForgeReq, ForgeResp},
    },
    run::{RunEvent, RunManager, RunReq},
    tui::{UiCmd, UiSnapshot, feed::Entry, theme::Theme},
};
use ratatui::{
    crossterm::event::{KeyEvent, MouseEvent},
    layout::Rect,
};
use std::{path::PathBuf, time::Instant};

// a transient value passed by reference; boxing Data would only add an allocation per delivery
#[allow(clippy::large_enum_variant)]
pub enum Msg {
    Key(KeyEvent),
    Mouse(MouseEvent, Option<HitId>),
    Paste(String),
    Shown,
    Hidden,
    Focus(bool),
    Tick,
    Data(Data),
}

pub enum Data {
    Snap,
    Feed,
    Git(u64, GitResp),
    Forge(u64, ForgeResp),
    Cloud(u64, CloudResp),
    Run(RunEvent),
    RunTick,
    Update(Option<String>),
    // a cleanup step of the closing phase ended
    Closing(Report),
}

pub enum Effect {
    Git(GitReq),
    Forge(ForgeReq),
    Cloud(CloudReq),
    Run(RunReq),
    Ui(UiCmd),
    OpenDiff(Box<Entry>),
    Go(Route),
    OpenProject(ProjectRef),
    Start(StartReq),
    // started on a thread since it waits on the network
    StartCloud(super::attach::CloudStart),
    StopSession,
    Toast(Toast),
    Modal(Modal),
    CloseModal,
    Bell,
    // may ask first, like `q`
    Quit,
    // leaves through the closing phase, for a confirm card that already asked
    Exit,
    OpenUrl(String),
    Clipboard(String),
    Edit(PathBuf),
    SetConfig { key: String, value: String },
    All(Vec<Effect>),
}

// `generation` is stamped by the shell on every request effect so a view can drop answers to questions it no longer asks
pub struct Fx {
    pub list: Vec<Effect>,
    pub generation: u64,
}

impl Fx {
    pub fn new(generation: u64) -> Self {
        Self {
            list: Vec::new(),
            generation,
        }
    }

    pub fn push(&mut self, e: Effect) {
        self.list.push(e);
    }

    pub fn toast(&mut self, t: Toast) {
        self.list.push(Effect::Toast(t));
    }
}

pub struct Ui<'a> {
    pub theme: Theme,
    pub now: Instant,
    pub wall_ms: u64,
    pub focused: bool,
    pub epoch: Instant,
    pub motion: crate::settings::Motion,
    pub settings: &'a Settings,
    pub snap: Option<&'a UiSnapshot>,
    pub sess: &'a super::session::Sessions,
    pub scope: &'a Scope,
    pub runs: &'a RunManager,
    pub area: Rect,
}

pub struct Hint {
    pub keys: Vec<(&'static str, &'static str)>,
    pub mouse: bool,
    // printable keys belong to a text input, so global shortcuts stand down
    pub captures_text: bool,
    pub busy: bool,
}

impl Hint {
    pub fn keys(keys: Vec<(&'static str, &'static str)>) -> Self {
        Self {
            keys,
            mouse: true,
            captures_text: false,
            busy: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitId {
    Tab(Route),
    Row { list: u8, index: usize },
    FeedRow(u64),
    Scroll(u8),
    Button(u8),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HitMap {
    pub regions: Vec<(Rect, HitId)>,
    pub cursor: Option<(u16, u16)>,
    // view switches move these as units; empty means find the boxes
    pub parts: Vec<Rect>,
}

impl HitMap {
    // the last region pushed wins, so overlays pushed later sit on top
    pub fn at(&self, x: u16, y: u16) -> Option<HitId> {
        self.regions
            .iter()
            .rev()
            .find(|(r, _)| x >= r.x && x < r.right() && y >= r.y && y < r.bottom())
            .map(|(_, id)| *id)
    }

    pub fn push(&mut self, r: Rect, id: HitId) {
        self.regions.push((r, id));
    }

    pub fn part(&mut self, r: Rect) {
        if r.area() > 0 {
            self.parts.push(r);
        }
    }
}

pub enum Toast {
    Ok(String),
    Warn(String),
    Err(String),
}

// shell-level overlays; session prompts (pairing, revoke, SAS) are drawn from the session snapshot instead
pub enum Modal {
    Confirm {
        title: String,
        body: String,
        yes: Box<Effect>,
    },
    Text {
        title: String,
        label: String,
        initial: String,
        submit: Box<dyn Fn(String) -> Effect>,
    },
    Card {
        title: String,
        lines: Vec<String>,
    },
    List {
        title: String,
        lines: Vec<String>,
        items: Vec<String>,
    },
    Folder(Box<super::folder::FolderAsk>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_topmost_region_wins_and_misses_are_none() {
        let mut m = HitMap::default();
        m.push(Rect::new(0, 0, 10, 5), HitId::Scroll(0));
        m.push(Rect::new(2, 1, 3, 1), HitId::Button(1));
        assert_eq!(m.at(3, 1), Some(HitId::Button(1)));
        assert_eq!(m.at(6, 1), Some(HitId::Scroll(0)));
        assert_eq!(m.at(10, 0), None);
        assert_eq!(m.at(0, 5), None);
    }
}
