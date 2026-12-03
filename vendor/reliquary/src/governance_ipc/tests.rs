use super::*;
use std::thread;

fn endpoint() -> (tempfile::TempDir, GovernanceIpcEndpoint) {
    let directory = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let endpoint = GovernanceIpcEndpoint::for_profile(directory.path(), ProfileId::new()).unwrap();
    (directory, endpoint)
}

#[test]
fn exchanges_one_request_with_the_profile_listener() {
    let (_directory, endpoint) = endpoint();
    let mut listener = GovernanceIpcListener::bind(&endpoint).unwrap();
    assert_eq!(
        GovernanceIpcListener::bind(&endpoint).err(),
        Some(GovernanceIpcError::Unavailable),
    );
    let server = thread::spawn(move || {
        listener
            .serve_one(|input: String| format!("Local {input}"))
            .unwrap();
    });
    let reply: String = endpoint.call(&"request").unwrap();
    assert_eq!(reply, "Local request");
    server.join().unwrap();
    assert_eq!(
        endpoint.call::<_, String>(&"request").err(),
        Some(GovernanceIpcError::Unavailable)
    );
}

#[test]
fn permits_owned_connections_to_complete_independently() {
    let (_directory, endpoint) = endpoint();
    let mut listener = GovernanceIpcListener::bind(&endpoint).unwrap();
    let first_endpoint = endpoint.clone();
    let first = thread::spawn(move || first_endpoint.call::<_, u32>(&10u32).unwrap());
    let mut first_connection = listener.accept().unwrap();
    let second = thread::spawn(move || endpoint.call::<_, u32>(&20u32).unwrap());
    let mut second_connection = listener.accept().unwrap();
    let second_request: u32 = second_connection.receive().unwrap();
    second_connection.reply(&(second_request + 2)).unwrap();
    assert_eq!(second.join().unwrap(), 22);

    let handler = thread::spawn(move || {
        let first_request: u32 = first_connection.receive().unwrap();
        first_connection.reply(&(first_request + 1)).unwrap();
    });
    assert_eq!(first.join().unwrap(), 11);
    handler.join().unwrap();
}

#[test]
fn rejects_bad_frames_before_dispatch() {
    let (_directory, endpoint) = endpoint();
    assert_eq!(
        endpoint.call::<_, String>(&"x".repeat(MAX_FRAME)).err(),
        Some(GovernanceIpcError::FrameSize),
    );
    let mut listener = GovernanceIpcListener::bind(&endpoint).unwrap();
    let handler = thread::spawn(move || {
        for expected in [GovernanceIpcError::FrameSize, GovernanceIpcError::Payload] {
            let result =
                listener.serve_one(|_: String| -> String { panic!("invalid frame dispatched") });
            assert_eq!(result, Err(expected));
        }
    });

    runtime().unwrap().block_on(async {
        for (size, bytes) in [(MAX_FRAME + 1, &b""[..]), (1, &b"!"[..])] {
            let mut stream = native::connect(&endpoint.0).await.unwrap();
            stream.write_u32_le(size as u32).await.unwrap();
            stream.write_all(bytes).await.unwrap();
            let closed = tokio::time::timeout(IO_TIMEOUT, stream.read_u8())
                .await
                .unwrap();
            assert!(closed.is_err());
        }
    });
    handler.join().unwrap();
}

#[cfg(unix)]
#[test]
fn refuses_a_profile_directory_accessible_to_other_users() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let endpoint = GovernanceIpcEndpoint::for_profile(directory.path(), ProfileId::new());
    assert_eq!(endpoint.err(), Some(GovernanceIpcError::Endpoint));
}
