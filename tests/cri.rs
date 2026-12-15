//! Drives `fastcon cri` over its socket like a kubelet would. Pulls alpine:
//! FASTCON_TEST_CRI=1 cargo test --features cri --test cri. Skipped when unset.
#![cfg(all(feature = "cri", target_os = "linux"))]

#[allow(clippy::all, dead_code)]
mod api {
    tonic::include_proto!("runtime.v1");
}
use api::image_service_client::ImageServiceClient;
use api::runtime_service_client::RuntimeServiceClient;
use api::*;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tonic::transport::Channel;

struct Server(std::process::Child, PathBuf);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn children(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default().trim().to_string()
}

async fn wait_exited(rt: &mut RuntimeServiceClient<Channel>, id: &str) -> ContainerStatus {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let s = rt.container_status(ContainerStatusRequest { container_id: id.into(), ..Default::default() }).await.unwrap().into_inner().status.unwrap();
        if s.state == ContainerState::ContainerExited as i32 {
            return s;
        }
        assert!(Instant::now() < until, "container {id} still {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn pod_lifecycle() {
    if std::env::var_os("FASTCON_TEST_CRI").is_none() {
        return eprintln!("FASTCON_TEST_CRI unset, skipping");
    }
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cri-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let sock = tmp.join("cri.sock");
    // shortcut: uses the user's data dir (image cache, cri/state.json): overlayfs needs a real Linux
    // filesystem, which target/ may not be. Don't run it next to a `fastcon cri` you care about.
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_fastcon")).args(["cri", "--listen"]).arg(format!("unix://{}", sock.display())).spawn().unwrap();
    let server = Server(child, tmp.clone());
    let until = Instant::now() + Duration::from_secs(10);
    while !sock.exists() {
        assert!(Instant::now() < until, "server did not start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let channel = tonic::transport::Endpoint::from_static("http://[::]")
        .connect_with_connector(tower::service_fn(move |_| {
            let sock = sock.clone();
            async move { Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tokio::net::UnixStream::connect(sock).await?)) }
        }))
        .await
        .unwrap();
    let (mut rt, mut img) = (RuntimeServiceClient::new(channel.clone()), ImageServiceClient::new(channel));

    let v = rt.version(VersionRequest::default()).await.unwrap().into_inner();
    assert_eq!((v.runtime_name.as_str(), v.runtime_api_version.as_str()), ("fastcon", "v1"));

    // 1. Pull.
    let alpine = || Some(ImageSpec { image: "alpine".into(), ..Default::default() });
    let pulled = img.pull_image(PullImageRequest { image: alpine(), ..Default::default() }).await.unwrap().into_inner();
    assert!(pulled.image_ref.starts_with("sha256:"), "{}", pulled.image_ref);
    let st = img.image_status(ImageStatusRequest { image: alpine(), ..Default::default() }).await.unwrap().into_inner();
    assert_eq!(st.image.unwrap().id, pulled.image_ref);

    // 2. A pod and a container that prints and exits 3.
    let pod_config = PodSandboxConfig {
        metadata: Some(PodSandboxMetadata { name: "web".into(), uid: "u1".into(), namespace: "default".into(), attempt: 0 }),
        log_directory: tmp.join("logs").display().to_string(),
        labels: [("app".to_string(), "web".to_string())].into(),
        ..Default::default()
    };
    let pod = rt
        .run_pod_sandbox(RunPodSandboxRequest { config: Some(pod_config.clone()), ..Default::default() })
        .await
        .unwrap()
        .into_inner()
        .pod_sandbox_id;
    let mut start = async |name: &str, script: &str| {
        let config = ContainerConfig {
            metadata: Some(ContainerMetadata { name: name.into(), attempt: 0 }),
            image: alpine(),
            command: vec!["sh".into(), "-c".into(), script.into()],
            log_path: format!("{name}.log"),
            labels: [("role".to_string(), name.to_string())].into(),
            ..Default::default()
        };
        let req = CreateContainerRequest { pod_sandbox_id: pod.clone(), config: Some(config), sandbox_config: Some(pod_config.clone()) };
        let id = rt.create_container(req).await.unwrap().into_inner().container_id;
        rt.start_container(StartContainerRequest { container_id: id.clone() }).await.unwrap();
        id
    };
    let hello = start("hello", "echo hello; exit 3").await;
    // 4. Localhost between two containers of the pod: a one-shot listener and a client retrying until it answers.
    let listener = start("listener", "nc -l -p 8080 -s 127.0.0.1 -e echo pong; sleep 300").await;
    let client = start("client", "for i in $(seq 100); do r=$(nc 127.0.0.1 8080 </dev/null) && [ -n \"$r\" ] && echo \"got $r\" && exit 0; sleep 0.1; done; exit 1").await;

    // 3. Exit code, timestamps and the CRI log line.
    let s = wait_exited(&mut rt, &hello).await;
    let log = std::fs::read_to_string(&s.log_path).unwrap();
    eprintln!("hello.log: {log}");
    assert_eq!(s.exit_code, 3);
    assert!(s.created_at > 0 && s.started_at >= s.created_at && s.finished_at >= s.started_at, "{s:?}");
    assert_eq!(s.labels.get("role").map(String::as_str), Some("hello"));
    let fields: Vec<&str> = log.lines().next().unwrap().splitn(4, ' ').collect();
    assert_eq!(&fields[1..], ["stdout", "F", "hello"]);
    assert!(fields[0].len() == 30 && fields[0].ends_with('Z') && fields[0].as_bytes()[10] == b'T', "RFC 3339 nano time: {}", fields[0]);

    let c = wait_exited(&mut rt, &client).await;
    let clog = std::fs::read_to_string(&c.log_path).unwrap();
    eprintln!("client.log: {clog}");
    assert_eq!(c.exit_code, 0);
    assert!(clog.contains(" stdout F got pong\n"));

    let only = |pod: &str| Some(ContainerFilter { pod_sandbox_id: pod.into(), ..Default::default() });
    let list = rt.list_containers(ListContainersRequest { filter: only(&pod) }).await.unwrap().into_inner().containers;
    assert_eq!(list.len(), 3);
    let running = ContainerFilter { state: Some(ContainerStateValue { state: ContainerState::ContainerRunning as i32 }), ..Default::default() };
    let list = rt.list_containers(ListContainersRequest { filter: Some(running) }).await.unwrap().into_inner().containers;
    assert_eq!(list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), [listener.as_str()]);
    let pods = rt.list_pod_sandbox(ListPodSandboxRequest::default()).await.unwrap().into_inner().items;
    assert_eq!(pods.len(), 1);
    assert_eq!(pods[0].labels.get("app").map(String::as_str), Some("web"));

    // 5. Stop and remove: no processes left behind.
    let server_pid = server.0.id();
    assert_ne!(children(server_pid), "", "holder and listener run as the server's children");
    rt.stop_pod_sandbox(StopPodSandboxRequest { pod_sandbox_id: pod.clone() }).await.unwrap();
    let s = rt.container_status(ContainerStatusRequest { container_id: listener.clone(), ..Default::default() }).await.unwrap().into_inner().status.unwrap();
    assert_eq!(s.state, ContainerState::ContainerExited as i32);
    let p = rt.pod_sandbox_status(PodSandboxStatusRequest { pod_sandbox_id: pod.clone(), ..Default::default() }).await.unwrap().into_inner();
    assert_eq!(p.status.unwrap().state, PodSandboxState::SandboxNotready as i32);
    rt.remove_pod_sandbox(RemovePodSandboxRequest { pod_sandbox_id: pod.clone() }).await.unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !children(server_pid).is_empty() {
        assert!(Instant::now() < until, "left behind: {}", children(server_pid));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(rt.list_pod_sandbox(ListPodSandboxRequest::default()).await.unwrap().into_inner().items.is_empty());
    assert!(rt.list_containers(ListContainersRequest::default()).await.unwrap().into_inner().containers.is_empty());
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| Path::new(&std::env::var_os("HOME").unwrap()).join(".local/share"));
    for id in [&hello, &listener, &client] {
        let scratch = data.join("fastcon/containers").join(format!("cri-{id}"));
        assert!(!scratch.exists(), "left behind: {}", scratch.display());
    }
    eprintln!("CRI pod lifecycle OK");
}
