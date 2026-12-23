#![deny(unsafe_code)]

pub mod bench;
pub mod cli;
pub mod cloud;
pub mod config;
pub mod ctl;
pub mod delta;
pub mod detach;
pub mod doctor;
pub mod exec;
pub mod git;
pub mod links;
pub mod loops;
pub mod merge;
pub mod output;
pub mod peer;
pub mod project_ctx;
pub mod proto;
pub mod release_sig;
pub mod remote;
pub mod run;
pub mod settings;
pub mod settle;
pub mod skills;

pub mod crypto {
    pub mod approvals;
    pub mod kem;
    pub mod noise;
    pub mod shared;
    pub mod trust;
}

pub mod net {
    pub mod conn;
    pub mod discover;
    pub mod rpc;
}

pub mod ignore {
    pub mod repo;
    pub mod rules;
}

pub mod index {
    pub mod persist;
    pub mod scan;
    pub mod tree;
}

pub mod guest;
pub mod host;
#[allow(unsafe_code)]
pub mod sys;
pub mod tui;
pub mod update;
