//! Internal CPP must not launch the host compiler unless hosted include roots
//! are actually consulted, and repeated files must reuse one probe.
#![cfg(feature = "internal-cpp")]

use std::{fs, path::PathBuf, process::{Command, Output}};

const BIN: &str = env!("CARGO_BIN_EXE_mini-c");

struct Fixture {
    dir: PathBuf,
    log: PathBuf,
    include: PathBuf,
    cc: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "minic-cc-launch-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap().as_nanos()
        ));
        let include = dir.join("host-include");
        fs::create_dir_all(&include).unwrap();
        let cc = dir.join("fake-cc.sh");
        fs::write(&cc, concat!(
            "#!/bin/sh\n",
            "printf '%s\\n' \"$*\" >> \"$MINI_C_CC_LOG\"\n",
            "printf '%s\\n' \"$MINI_C_CC_INCLUDE\"\n",
        )).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&cc, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { log: dir.join("cc.log"), dir, include, cc }
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(name);
        fs::write(&path, contents).unwrap();
        path
    }

    fn write_include(&self, name: &str, contents: &str) {
        fs::write(self.include.join(name), contents).unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(BIN);
        command
            .env("CC", &self.cc)
            .env("MINI_C_CC_LOG", &self.log)
            .env("MINI_C_CC_INCLUDE", &self.include);
        command
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.log).unwrap_or_default()
            .lines().map(str::to_owned).collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn assert_success(output: &Output, context: &str) {
    assert!(output.status.success(), "{context}: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr));
}

#[test]
fn headerless_inputs_and_dump_predefined_do_not_launch_host_cc() {
    let fixture = Fixture::new();
    let first = fixture.write("first.c", "int first;\n");
    let second = fixture.write("second.c", "int second;\n");

    for cpp in ["internal", "internal-stream"] {
        let output = fixture.command()
            .args(["check", &format!("--cpp={cpp}")])
            .arg(&first).arg(&second)
            .output().unwrap();
        assert_success(&output, cpp);
        assert!(fixture.calls().is_empty(),
            "{cpp} launched host cc: {:?}", fixture.calls());
    }

    fixture.write("local.h", "#define LOCAL_VALUE 7\n");
    let local = fixture.write("local.c",
        "#include \"local.h\"\nint local_value = LOCAL_VALUE;\n");
    let builtin = fixture.write("builtin.c",
        "#include <stddef.h>\nint size = (int)sizeof(size_t);\n");
    for (name, path) in [("local", &local), ("builtin", &builtin)] {
        let output = fixture.command()
            .args(["check", "--cpp=internal"])
            .arg(path).output().unwrap();
        assert_success(&output, name);
        assert!(fixture.calls().is_empty(),
            "{name} include launched host cc: {:?}", fixture.calls());
    }

    let dump = fixture.command()
        .args(["dump-predefined"])
        .output().unwrap();
    assert_success(&dump, "dump-predefined");
    let text = String::from_utf8(dump.stdout).unwrap();
    assert!(text.lines().any(|line| line == "#define __STDC__ 1"), "{text}");
    assert!(fixture.calls().is_empty(),
        "dump-predefined launched host cc: {:?}", fixture.calls());
}

#[test]
fn hosted_include_resolution_uses_one_cached_host_cc_probe() {
    let fixture = Fixture::new();
    fixture.write_include("host_probe.h", "#define HOST_PROBE_VALUE 42\n");
    let source = concat!(
        "#include <host_probe.h>\n",
        "#if HOST_PROBE_VALUE != 42\n",
        "#error host header was not found\n",
        "#endif\n",
        "int value = HOST_PROBE_VALUE;\n",
    );
    let first = fixture.write("first.c", source);
    let second = fixture.write("second.c", source);

    let output = fixture.command()
        .args(["check", "--cpp=internal"])
        .arg(&first).arg(&second)
        .output().unwrap();
    assert_success(&output, "hosted include");
    let calls = fixture.calls();
    assert_eq!(calls, vec!["-print-file-name=include"],
        "repeated hosted compilations must reuse one host include probe");

    let nostdinc = fixture.command()
        .args(["check", "--cpp=internal", "-nostdinc"])
        .arg(&first)
        .output().unwrap();
    assert!(!nostdinc.status.success(), "-nostdinc must not find host include");
    assert_eq!(fixture.calls(), calls, "-nostdinc must not launch host cc");
}
