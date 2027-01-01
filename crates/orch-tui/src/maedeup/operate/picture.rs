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
    Opening(PathBuf, Receiver<bool>, Option<(Basis, Option<String>)>),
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
        let mut detail = None;
        let (text, doubted) = match self.picture.take() {
            None => return,
            Some(Picture::Asked(reply, doubted)) => match reply.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.picture = Some(Picture::Asked(reply, doubted));
                    return;
                }
                Ok(Ok(ProofOpen::File(path))) => {
                    let (done, shown) = mpsc::channel();
                    let (path, viewer) = (path.as_path().to_owned(), Arc::clone(&self.viewer));
                    let file = path.clone();
                    thread::spawn(move || {
                        let _ = done.send(viewer(&file));
                    });
                    self.picture = Some(Picture::Opening(path, shown, doubted));
                    return;
                }
                Ok(Ok(ProofOpen::NotOpened(ActionStatus::Stale))) => (T::Stale, doubted),
                Ok(Ok(ProofOpen::NotOpened(_))) => (T::Rejected, doubted),
                Ok(Err(LinkError::ReadOnly)) => (T::NoRights, doubted),
                Ok(Err(LinkError::InvalidAction)) => (T::NotNow, doubted),
                // The action before may have been carried out, so nobody is told to try again.
                Ok(Err(LinkError::Late)) => match doubted {
                    Some((basis, about)) => return self.doubt(T::NoAnswer, basis, about),
                    None => (T::Late, None),
                },
                // Nothing was opened, so asking again is safe.
                Ok(Err(LinkError::Offline)) | Err(TryRecvError::Disconnected) => {
                    (self.away, doubted)
                }
                // The engine named another file than the page shows.
                Ok(Err(_)) => (T::LoadFailed, doubted),
            },
            Some(Picture::Opening(path, shown, doubted)) => match shown.try_recv() {
                Err(TryRecvError::Empty) => {
                    self.picture = Some(Picture::Opening(path, shown, doubted));
                    return;
                }
                Ok(true) => (T::PictureOpened, doubted),
                Ok(false) | Err(TryRecvError::Disconnected) => {
                    detail = Some(path.display().to_string());
                    (T::PicturePath, doubted)
                }
            },
        };
        self.notice = Some(Notice {
            text,
            detail,
            about: None,
        });
        if doubted.is_some() {
            // No answer about a picture says anything about the action before it.
            self.unsure = doubted;
            self.picture_word = Some(text);
            self.look_again();
        }
    }
}
