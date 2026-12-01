use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
};

pub struct BareRepo(pub PathBuf);

impl BareRepo {
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("mica-git-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let repo = Self(dir);
        repo.git(
            &[
                "init",
                "--quiet",
                "--bare",
                "--template=",
                "--object-format=sha1",
                "--initial-branch=main",
                ".",
            ],
            b"",
        );
        repo
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.0.join("config.global"))
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.org",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    pub fn run(&self, args: &[&str], input: &[u8]) -> std::process::Output {
        let mut child = self
            .command(args)
            .spawn()
            .expect("Git CLI is required for pack interoperability tests");
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    pub fn git(&self, args: &[&str], input: &[u8]) -> Vec<u8> {
        let output = self.run(args, input);
        assert!(
            output.stderr.is_empty(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    pub fn line(&self, args: &[&str], input: &[u8]) -> String {
        String::from_utf8(self.git(args, input))
            .unwrap()
            .trim_end()
            .into()
    }
}

impl Drop for BareRepo {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove temporary bare repository");
    }
}
