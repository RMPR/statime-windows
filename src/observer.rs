use std::{path::Path, time::Instant};

use statime::{
    config::TimePropertiesDS,
    observability::{
        current::CurrentDS, default::DefaultDS, parent::ParentDS, port::PortDS, PathTraceDS,
    },
};
use tokio::{
    io::AsyncWriteExt,
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    task::JoinHandle,
};

use crate::{
    config::Config,
    metrics::exporter::{ObservableState, ProgramData},
};

/// Size of the buffer windows reserves for data we wrote to the pipe, but that
/// has not been read yet by the client. This should fit the entire state.
const PIPE_BUFFER_SIZE: u32 = 64 * 1024;

/// Observable version of the InstanceState struct
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservableInstanceState {
    /// A concrete implementation of the PTP Default dataset (IEEE1588-2019
    /// section 8.2.1)
    pub default_ds: DefaultDS,
    /// A concrete implementation of the PTP Current dataset (IEEE1588-2019
    /// section 8.2.2)
    pub current_ds: CurrentDS,
    /// A concrete implementation of the PTP Parent dataset (IEEE1588-2019
    /// section 8.2.3)
    pub parent_ds: ParentDS,
    /// A concrete implementation of the PTP Time Properties dataset
    /// (IEEE1588-2019 section 8.2.4)
    pub time_properties_ds: TimePropertiesDS,
    /// A concrete implementation of the PTP Path Trace dataset (IEEE1588-2019
    /// section 16.2.2)
    pub path_trace_ds: PathTraceDS,
    /// Port datasets for all the ports.
    pub port_ds: Vec<PortDS>,
}

pub async fn spawn(
    config: &Config,
    instance_state_receiver: tokio::sync::watch::Receiver<ObservableInstanceState>,
) -> JoinHandle<std::io::Result<()>> {
    let config = config.clone();
    tokio::spawn(async move {
        let result = observer(config, instance_state_receiver).await;
        if let Err(ref e) = result {
            log::warn!("Abnormal termination of the state observer: {e}");
            log::warn!("The state observer will not be available");
        }
        result
    })
}

async fn observer(
    config: Config,
    instance_state_receiver: tokio::sync::watch::Receiver<ObservableInstanceState>,
) -> std::io::Result<()> {
    let start_time = Instant::now();

    let path = match config.observability.observation_path {
        Some(ref path) => path,
        None => return Ok(()),
    };

    let mut listener = create_named_pipe(path, true)?;

    loop {
        listener.connect().await?;

        // Immediately create the pipe instance for the next client, so that there is
        // always one available to connect to.
        let mut stream = std::mem::replace(&mut listener, create_named_pipe(path, false)?);

        let observe = ObservableState {
            program: ProgramData::with_uptime(start_time.elapsed().as_secs_f64()),
            instance: instance_state_receiver.borrow().to_owned(),
        };

        // A misbehaving client should not take down the observer for everybody else.
        if let Err(e) = write_json(&mut stream, &observe).await {
            log::debug!("Could not write state to observer: {e}");
        }

        // Closing our end of the pipe signals the end of the data to the client. Data
        // that was not yet read by the client stays available to it.
        drop(stream);
    }
}

fn other_error<T>(msg: String) -> std::io::Result<T> {
    use std::io::{Error, ErrorKind};
    Err(Error::new(ErrorKind::Other, msg))
}

/// Create a named pipe on which only we can send data.
///
/// Statime needs to run with elevated rights to be able to adjust the system
/// clock, but clients should not need those to read the state. With the
/// default security settings of a named pipe, everyone is allowed to read
/// from it, but only administrators and the user that created it can write to
/// it. Since the pipe is outbound only, reading is all clients ever need to do.
fn create_named_pipe(path: &Path, first: bool) -> std::io::Result<NamedPipeServer> {
    if !path.as_os_str().to_string_lossy().starts_with(r"\\.\pipe\") {
        return other_error(format!(
            r"Could not create observe pipe at {path:?}: the path of a named pipe must start with \\.\pipe\"
        ));
    }

    ServerOptions::new()
        .access_inbound(false)
        .access_outbound(true)
        // Ensure nobody else is already (maliciously or not) serving this pipe
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .out_buffer_size(PIPE_BUFFER_SIZE)
        .create(path)
        .or_else(|e| other_error(format!("Could not create observe pipe at {path:?}: {e}")))
}

pub async fn write_json<T>(stream: &mut NamedPipeServer, value: &T) -> std::io::Result<()>
where
    T: serde::Serialize,
{
    let bytes = serde_json::to_vec(value).unwrap();
    stream.write_all(&bytes).await
}
