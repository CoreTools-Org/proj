use crate::tui::app::{
    chrome::HeaderStatus,
    msg::{Fx, Hint, HitMap, Msg, Ui},
};
use ratatui::{Frame, layout::Rect};
use std::time::{Duration, Instant};

pub mod account;
pub mod boot;
pub mod builds;
pub mod closing;
pub mod common;
pub mod dashboard;
pub mod git;
pub mod help;
pub mod home;
pub mod jobs;
pub mod machines;
pub mod overview;
pub mod remote;
pub mod sync;
pub mod telemetry;

pub trait View {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool;
    fn prepare(&mut self, _area: Rect, _ui: &Ui) {}
    fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap;
    // None means sleep; must be None when !ui.focused
    fn deadline(&self, ui: &Ui) -> Option<Instant>;
    fn hint(&self, ui: &Ui) -> Hint;
    fn status(&self, _ui: &Ui, _up: Option<Duration>) -> HeaderStatus {
        HeaderStatus::default()
    }
}
