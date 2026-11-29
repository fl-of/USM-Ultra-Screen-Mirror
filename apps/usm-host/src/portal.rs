//! XDG desktop portal ScreenCast request.
//!
//! The portal hands back a PipeWire remote fd plus a node id. Both must stay
//! alive for as long as the capture runs, so the request is made on a
//! dedicated thread that parks forever after publishing the fd to the main
//! thread.

use std::os::fd::AsRawFd;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

use anyhow::{anyhow, Result};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::PersistMode;

#[derive(Clone, Copy, Debug)]
pub struct PortalStream {
    /// Raw fd of the PipeWire remote. Owned by the portal thread.
    pub fd: i32,
    pub node_id: u32,
}

pub fn request_screencast(cursor: bool) -> Result<PortalStream> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("usm-portal".into())
        .spawn(move || {
            if let Err(err) = run(&tx, cursor) {
                let _ = tx.send(Err(err.to_string()));
            }
        })?;

    match rx.recv_timeout(Duration::from_secs(180)) {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(message)) => Err(anyhow!("screen cast portal: {message}")),
        Err(_) => Err(anyhow!(
            "timed out waiting for the screen cast dialog (180 s)"
        )),
    }
}

fn run(tx: &Sender<Result<PortalStream, String>>, cursor: bool) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async move {
        let proxy = Screencast::new().await?;
        let session = proxy.create_session(Default::default()).await?;

        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(if cursor {
                        CursorMode::EMBEDDED
                    } else {
                        CursorMode::HIDDEN
                    })
                    .set_sources(SourceType::MONITOR)
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::DoNot),
            )
            .await?;

        let response = proxy
            .start(&session, None, Default::default())
            .await?
            .response()?;

        let stream = response
            .streams()
            .first()
            .ok_or_else(|| anyhow!("portal returned no streams"))?;
        let node_id = stream.pipe_wire_node_id();

        let fd = proxy
            .open_pipe_wire_remote(&session, Default::default())
            .await?;
        let raw = fd.as_raw_fd();

        tx.send(Ok(PortalStream {
            fd: raw,
            node_id,
        }))
        .ok();

        // Keep `fd`, `session` and `proxy` alive for the process lifetime.
        std::mem::forget(fd);
        std::future::pending::<()>().await;

        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    })
}
