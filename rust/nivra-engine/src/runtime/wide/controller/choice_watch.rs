use crate::runtime::{
    Result,
    controller_events::{Event, Notify},
};
use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
};
use std::{
    fs,
    mem::MaybeUninit,
    os::unix::{fs::DirBuilderExt, net::UnixStream},
    path::Path,
    thread,
};

/// Atomically published controls, cash entries, options entries and
/// qualification rungs can come from a desk lane turn, an operator command or
/// the nightly scoreboard in a separate process.
pub(crate) struct ChoiceWatch {
    _stop: UnixStream,
}

impl ChoiceWatch {
    pub(crate) fn start(root: &Path, notify: Notify) -> Result<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        let entries = |name: &str| -> Result<_> {
            let dir = root.join(name);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            Ok(inotify::add_watch(
                &fd,
                &dir,
                WatchFlags::CREATE | WatchFlags::MOVED_TO | WatchFlags::DELETE,
            )?)
        };
        let entries = [
            entries("entries")?,
            entries(crate::runtime::strategy_library::options::ENTRIES)?,
        ];
        let control = inotify::add_watch(
            &fd,
            root,
            WatchFlags::MOVED_TO | WatchFlags::DELETE | WatchFlags::CLOSE_WRITE,
        )?;
        let (stop, stop_reader) = UnixStream::pair()?;
        thread::Builder::new()
            .name("strategy-choice".into())
            .spawn(move || {
                let mut buffer = [MaybeUninit::uninit(); 4096];
                let mut reader = inotify::Reader::new(&fd, &mut buffer);
                let mut poll_fds = [
                    PollFd::new(&fd, PollFlags::IN),
                    PollFd::new(&stop_reader, PollFlags::IN),
                ];
                loop {
                    match poll(&mut poll_fds, None) {
                        Ok(_) if !poll_fds[1].revents().is_empty() => break,
                        Ok(_) if poll_fds[0].revents().contains(PollFlags::IN) => {}
                        Err(Errno::INTR) => continue,
                        _ => {
                            eprintln!("strategy_choice_watch_failed");
                            break;
                        }
                    }
                    loop {
                        match reader.next() {
                            Ok(event) => {
                                let name = event.file_name().map(|name| name.to_bytes());
                                if event.events().contains(ReadFlags::QUEUE_OVERFLOW)
                                    || (event.wd() == control
                                        && (name == Some(b"controls.json")
                                            || name
                                                == Some(
                                                    crate::runtime::strategy_library::qualification::FILE
                                                        .as_bytes(),
                                                )))
                                    || (entries.contains(&event.wd())
                                        && name.is_some_and(|name| {
                                            name.ends_with(b".json") && !name.starts_with(b".")
                                        }))
                                {
                                    notify.signal(Event::Choice);
                                }
                            }
                            Err(Errno::AGAIN) => break,
                            Err(Errno::INTR) => continue,
                            Err(_) => {
                                eprintln!("strategy_choice_watch_failed");
                                return;
                            }
                        }
                    }
                }
            })?;
        Ok(Self { _stop: stop })
    }
}
