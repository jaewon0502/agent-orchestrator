//! Opening a screenshot of the proof (DESIGN.md §25.6, §27.5). The engine checks the file and the
//! link checks the path. Only that path is given to the system's viewer, without a shell.
use super::{Basis, LinkError, Notice, Operate, T, request_id};
use crate::link::ProofOpen;
use orch_contract::{ActionStatus, ProofBundle};
use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

pub(super) type Viewer = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

pub(super) enum Picture {
    /// With the result that nobody knew when it was asked for.
    Asked(
        Receiver<Result<ProofOpen, LinkError>>,
        Option<(Basis, Option<String>)>,
    ),
    Opening(PathBuf, Receiver<bool>),
}

/// Over SSH the picture would open on the other computer, or nowhere.
pub(super) fn open(path: &Path) -> bool {
    if ["SSH_TTY", "SSH_CONNECTION"]
        .iter()
        .any(|name| env::var_os(name).is_some())
    {
        return false;
    }
    let program = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let Ok(mut child) = Command::new(program)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    // Some viewers stay in the foreground. One that is still there after this long is open.
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => return false,
        }
    }
    thread::spawn(move || drop(child.wait()));
    true
}

impl Operate {
    pub(super) fn ask_picture(&mut self, bundle: &ProofBundle, id: &str, now: Instant) {
        let Some(dir) = self.state_dir.clone() else {
            return self.tell(T::NotNow);
        };
        let request = request_id();
        let asked = self.admitted(now, |watch, frame| {
            let bundle = Box::new(bundle.clone());
            watch.proof_open(frame, request.clone(), dir.clone(), bundle, id.to_owned())
        });
        match asked {
            Ok(reply) => {
                self.picture = Some(Picture::Asked(reply, self.unsure.take()));
                self.notice = None;
            }
            Err(LinkError::ReadOnly) => self.tell(T::NoRights),
            Err(LinkError::Offline) => self.tell(self.away),
            Err(_) => self.tell(T::Changed),
        }
    }

    pub(super) fn show_picture(&mut self) {
        match self.picture.take() {
            None => {}
            Some(Picture::Asked(reply, doubted)) => match reply.try_recv() {
                Err(TryRecvError::Empty) => self.picture = Some(Picture::Asked(reply, doubted)),
                answer => {
                    // No answer about a picture says anything about the action before it.
                    if doubted.is_some() {
                        self.unsure = doubted;
                    }
                    self.show_answer(answer);
                }
            },
            Some(Picture::Opening(path, shown)) => match shown.try_recv() {
                Err(TryRecvError::Empty) => self.picture = Some(Picture::Opening(path, shown)),
                Ok(true) => self.tell(T::PictureOpened),
                Ok(false) | Err(TryRecvError::Disconnected) => {
                    self.notice = Some(Notice {
                        text: T::PicturePath,
                        detail: Some(path.display().to_string()),
                        about: None,
                    });
                }
            },
        }
    }

    fn show_answer(&mut self, answer: Result<Result<ProofOpen, LinkError>, TryRecvError>) {
        match answer {
            Err(TryRecvError::Empty) => {}
            Ok(Ok(ProofOpen::File(path))) => {
                let (done, shown) = mpsc::channel();
                let (path, viewer) = (path.as_path().to_owned(), Arc::clone(&self.viewer));
                let file = path.clone();
                thread::spawn(move || {
                    let _ = done.send(viewer(&file));
                });
                self.picture = Some(Picture::Opening(path, shown));
            }
            Ok(Ok(ProofOpen::NotOpened(ActionStatus::Stale))) => self.tell(T::Stale),
            Ok(Ok(ProofOpen::NotOpened(_))) => self.tell(T::Rejected),
            Ok(Err(LinkError::ReadOnly)) => self.tell(T::NoRights),
            Ok(Err(LinkError::InvalidAction)) => self.tell(T::NotNow),
            // The action before may have been carried out, so nobody is told to try again.
            Ok(Err(LinkError::Late)) => match self.unsure.take() {
                Some((basis, about)) => self.doubt(T::NoAnswer, basis, about),
                None => self.tell(T::Late),
            },
            // Nothing was opened, so asking again is safe.
            Ok(Err(LinkError::Offline)) | Err(TryRecvError::Disconnected) => {
                self.tell(self.away);
            }
            // The engine named another file than the page shows.
            Ok(Err(_)) => self.tell(T::LoadFailed),
        }
    }
}
