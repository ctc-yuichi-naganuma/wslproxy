use super::*;

pub(super) fn test_config(max_header_bytes: usize) -> Config {
    use crate::config::{CliOverrides, FileConfig};
    Config::resolve(
        FileConfig {
            network_mode: Some("mirrored".into()),
            max_header_bytes: Some(max_header_bytes),
            header_timeout_ms: Some(2_000),
            ..Default::default()
        },
        CliOverrides::default(),
    )
    .unwrap()
}

pub(super) async fn connected_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let a = TcpStream::connect(addr).await.unwrap();
    let (b, _) = listener.accept().await.unwrap();
    (a, b)
}
