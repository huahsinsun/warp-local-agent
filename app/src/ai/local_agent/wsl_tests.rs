use super::WslPrompt;

#[test]
fn decodes_the_prompt_path_and_virtual_environment_verbatim() {
    let encoded = hex::encode(concat!(
        "Ubuntu\0developer\0",
        "1001\0",
        "/home/developer/研发 工作/.venv/bin:/usr/bin:/mnt/c/Windows\0",
        "/home/developer/研发 工作/.venv\0/home/developer/研发 工作\n",
    ));
    let prompt = WslPrompt::decode(&encoded).unwrap();
    assert_eq!(prompt.distro, "Ubuntu");
    assert_eq!(prompt.user, "developer");
    assert_eq!(prompt.uid, 1001);
    assert_eq!(
        prompt.path,
        "/home/developer/研发 工作/.venv/bin:/usr/bin:/mnt/c/Windows"
    );
    assert_eq!(
        prompt.virtual_env.as_deref(),
        Some("/home/developer/研发 工作/.venv")
    );
    assert_eq!(prompt.cwd, "/home/developer/研发 工作");
    assert_eq!(prompt.ssh_auth_sock, None);
}

#[test]
fn captures_the_ssh_agent_from_the_originating_shell() {
    let socket = "/tmp/ssh agent/agent.123";
    let encoded = hex::encode(
        [
            "Ubuntu",
            "developer",
            "1001",
            "/usr/bin",
            "",
            socket,
            "/home/developer\n",
        ]
        .join("\0"),
    );
    assert_eq!(
        WslPrompt::decode(&encoded)
            .unwrap()
            .ssh_auth_sock
            .as_deref(),
        Some(socket)
    );
}

#[test]
fn refuses_a_relative_or_missing_working_directory() {
    for pwd in ["relative\n", "", "/alias\n\n"] {
        let encoded = hex::encode(format!(
            "Ubuntu\0developer\0{uid}\0/usr/bin\0\0{pwd}",
            uid = 1000
        ));
        assert!(WslPrompt::decode(&encoded).is_none());
    }
}

#[test]
fn refuses_ambiguous_identity_and_truncated_environment() {
    for value in [
        "Ubuntu\0\0x\0/usr/bin\0\0/home/developer\n",
        "Ubuntu\0developer\0x\0/usr/bin\0\0/home/developer\n",
        "Ubuntu\0developer\0\0/usr/bin\0\0/home/developer\n",
        concat!("Ubuntu\0developer\0", "1000\0\0\0/home/developer\n"),
        concat!("Ubuntu\0developer\0", "1000\0/usr/bin\0/home/developer\n"),
    ] {
        assert!(WslPrompt::decode(&hex::encode(value)).is_none());
    }
}
