//! Lancer, tuer et arrêter les programmes ; fabriquer les boîtes.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use mailcore::Store;
use serde_json::{Value, json};

use super::porteur::{DONE, HELD, Role};
use super::{ME, Sabotage, Tools};
use crate::captures::{MARKER, isolated};

/// Large : le PC compile souvent pendant l'essai.
pub(super) const PATIENCE: Duration = Duration::from_secs(120);

/// Un répertoire neuf, qu'on n'efface que si on l'a fait.
pub(super) fn fresh(dir: &Utf8Path) -> Result<Utf8PathBuf> {
    if dir.exists() {
        ensure!(
            dir.join(MARKER).is_file(),
            "{dir} existe et n'est pas une boîte d'essai : rien n'est effacé"
        );
        // Le marqueur reste jusqu'au bout : un effacement interrompu se reprend.
        for entry in dir.read_dir_utf8()? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(path)
            } else if entry.file_name() == MARKER {
                Ok(())
            } else {
                std::fs::remove_file(path)
            }
            .with_context(|| format!("effacement de {path}"))?;
        }
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(MARKER), "")?;
    Ok(dir.to_owned())
}

pub(super) fn copy_dir(from: &Utf8Path, to: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in from.read_dir_utf8()? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Un programme lancé par l'essai. Quoi qu'il arrive, il ne lui survit pas.
struct Process {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Process {
    fn start(command: &mut Command, journal: &Utf8Path) -> Result<Self> {
        let journal = std::fs::File::options()
            .create(true)
            .append(true)
            .open(journal)?;
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(journal)
            .spawn()
            .with_context(|| format!("lancement de {}", command.get_program().display()))?;
        let stdin = child.stdin.take();
        let out = child.stdout.take().context("sans sortie")?;
        let (tell, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tell.send(line).is_err() {
                    return;
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines,
        })
    }

    fn line(&mut self) -> Result<String> {
        match self.lines.recv_timeout(PATIENCE) {
            Ok(line) => Ok(line),
            Err(RecvTimeoutError::Timeout) => bail!("un programme ne répond plus"),
            Err(RecvTimeoutError::Disconnected) => bail!(
                "un programme s'est arrêté de lui-même : {} — voir le journal",
                self.child.wait()?
            ),
        }
    }

    /// Tue net. Échoue si le programme avait déjà fini : la coupure n'aurait rien coupé.
    fn kill(mut self) -> Result<()> {
        ensure!(self.running()?, "le programme avait déjà fini");
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }

    fn running(&mut self) -> Result<bool> {
        Ok(self.child.try_wait()?.is_none())
    }

    /// L'arrêt normal : la fin de l'entrée standard.
    fn stop(mut self) -> Result<()> {
        drop(self.stdin.take());
        let until = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "l'arrêt normal a échoué : {status}");
                return Ok(());
            }
            ensure!(Instant::now() < until, "l'arrêt normal n'aboutit pas");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Un vrai `maild`, servi par l'entrée et la sortie standard : tout le service, sans jeton.
pub(super) struct Daemon {
    process: Process,
    asked: u64,
}

impl Daemon {
    pub(super) fn start(
        tools: &Tools,
        binary: &Utf8Path,
        store: &Utf8Path,
        profile: Option<&Utf8Path>,
    ) -> Result<Self> {
        let mut command = isolated(binary);
        command.args(["--store", store.as_str()]);
        if let Some(profile) = profile {
            command.args(["--profile", profile.as_str()]);
        }
        command.args(["stdio", "--protocol", "api"]);
        let process = Process::start(&mut command, &tools.work.join("journal.txt"))?;
        let mut daemon = Self { process, asked: 0 };
        daemon.call("server.hello", &Value::Null)?;
        Ok(daemon)
    }

    pub(super) fn call(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.asked += 1;
        let ask = json!({"jsonrpc": "2.0", "id": self.asked, "method": method, "params": params});
        let stdin = self.process.stdin.as_mut().context("entrée fermée")?;
        writeln!(stdin, "{ask}")?;
        stdin.flush()?;
        let mut said: Value = serde_json::from_str(&self.process.line()?)?;
        ensure!(said.get("error").is_none(), "{method} : {}", said["error"]);
        Ok(said["result"].take())
    }

    /// Les messages qu'une recherche rend, sans doublon.
    pub(super) fn found(&mut self, words: &str) -> Result<usize> {
        let said = self.call("search.query", &json!({"query": words, "limit": 500}))?;
        let rows = said["rows"].as_array().context("résultats")?;
        let ids: std::collections::BTreeSet<_> = rows.iter().map(|it| it["id"].as_i64()).collect();
        ensure!(ids.len() == rows.len(), "un message rendu deux fois");
        Ok(ids.len())
    }

    pub(super) fn begin(&mut self, kind: &str) -> Result<u64> {
        self.call("jobs.start", &json!({"kind": kind}))?["id"]
            .as_u64()
            .context("tâche sans numéro")
    }

    pub(super) fn job(&mut self, id: u64) -> Result<Value> {
        self.call("jobs.get", &json!({"id": id}))
    }

    /// Lance une tâche et attend sa fin.
    pub(super) fn work(&mut self, kind: &str) -> Result<()> {
        let id = self.begin(kind)?;
        let until = Instant::now() + PATIENCE;
        loop {
            let job = self.job(id)?;
            match job["state"].as_str() {
                Some("done") => return Ok(()),
                Some("queued" | "running") => {}
                _ => bail!("tâche {kind} : {job}"),
            }
            ensure!(Instant::now() < until, "tâche {kind} trop longue");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Lance l'indexation et tue le programme quand elle a passé `after` messages.
    pub(super) fn killed_while_indexing(mut self, after: u64) -> Result<()> {
        let id = self.begin("index")?;
        loop {
            let job = self.job(id)?;
            match job["state"].as_str() {
                Some("queued") => {}
                Some("running") if job["done"].as_u64().unwrap_or(0) < after => {}
                Some("running") => return self.kill(),
                _ => bail!("l'indexation a fini avant d'être coupée : {job}"),
            }
        }
    }

    pub(super) fn folder(&mut self, account: i64, path: &str) -> Result<Value> {
        let said = self.call("folders.list", &Value::Null)?;
        said.as_array()
            .context("dossiers")?
            .iter()
            .find(|it| it["account_id"] == account && it["path"] == path)
            .cloned()
            .with_context(|| format!("dossier {path} absent : {said}"))
    }

    /// Les lignes d'un dossier, telles que la liste les montre.
    pub(super) fn page(&mut self, account: i64, path: &str) -> Result<Vec<Value>> {
        let folder = self.folder(account, path)?["id"].clone();
        let said = self.call("messages.page", &json!({"folder": folder, "limit": 500}))?;
        Ok(said["rows"].as_array().context("page")?.clone())
    }

    pub(super) fn kill(self) -> Result<()> {
        self.process.kill()
    }

    pub(super) fn stop(self) -> Result<()> {
        self.process.stop()
    }
}

/// Le porteur : ce même exécutable, relancé.
pub(super) struct Porter(Process);

impl Porter {
    pub(super) fn start(
        tools: &Tools,
        store: &Utf8Path,
        role: Role,
        sabotage: Option<Sabotage>,
    ) -> Result<Self> {
        let here = Utf8PathBuf::try_from(std::env::current_exe()?)?;
        let mut command = isolated(&here);
        command.args(["essai-reel-porteur", "--store", store.as_str(), "--role"]);
        command.arg(name_of(role)?);
        if let Some(sabotage) = sabotage {
            command.args(["--sabotage", &name_of(sabotage)?]);
        }
        Ok(Self(Process::start(
            &mut command,
            &tools.work.join("journal.txt"),
        )?))
    }

    /// Attend que le porteur se dise retenu.
    pub(super) fn wait_held(&mut self) -> Result<()> {
        let said = self.0.line()?;
        ensure!(said == HELD, "le porteur devait s'arrêter : {said}");
        Ok(())
    }

    pub(super) fn wait_done(&mut self) -> Result<()> {
        while self.0.line()? != DONE {}
        Ok(())
    }

    pub(super) fn kill(self) -> Result<()> {
        self.0.kill()
    }

    /// Vrai si le coup est parti alors qu'il travaillait encore.
    pub(super) fn kill_if_running(mut self) -> Result<bool> {
        let running = self.0.running()? && self.0.lines.try_recv().is_err();
        self.0.child.kill()?;
        self.0.child.wait()?;
        Ok(running)
    }

    /// Un tour entier, puis l'arrêt normal.
    pub(super) fn through(mut self) -> Result<()> {
        self.wait_done()?;
        self.0.stop()
    }
}

fn name_of(value: impl clap::ValueEnum) -> Result<String> {
    Ok(value
        .to_possible_value()
        .context("valeur sans nom")?
        .get_name()
        .to_owned())
}

/// Le vrai `mail`, jusqu'au bout : son succès et ce qu'il écrit.
pub(super) fn mail(tools: &Tools, store: &Utf8Path, arguments: &[&str]) -> Result<(bool, String)> {
    let output = isolated(&tools.mail)
        .args(["--store", store.as_str()])
        .args(arguments)
        .stdin(Stdio::null())
        .output()?;
    let mut said = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        said.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    Ok((output.status.success(), said))
}

/// Lance le vrai `mail index` et le tue au bout de `delay`. Faux s'il avait déjà fini.
pub(super) fn mail_index_killed(tools: &Tools, store: &Utf8Path, delay: Duration) -> Result<bool> {
    let mut command = isolated(&tools.mail);
    command.args(["--store", store.as_str(), "index"]);
    let mut process = Process::start(&mut command, &tools.work.join("journal.txt"))?;
    // « indexation en cours » : le store est ouvert, le travail commence.
    while !process.line()?.contains("en cours") {}
    std::thread::sleep(delay);
    let running = process.running()?;
    process.child.kill()?;
    process.child.wait()?;
    Ok(running)
}

/// Un profil Thunderbird inventé de `count` messages, sans aucun compte.
pub(super) fn profile(dir: &Utf8Path, count: usize, late: usize) -> Result<()> {
    let folder = dir.join("Mail").join("Local Folders");
    std::fs::create_dir_all(&folder)?;
    let mut mbox = Vec::new();
    for rank in 0..count + late {
        let word = if rank < count { "carton" } else { "arrivage" };
        mbox.extend_from_slice(b"From - Mon Dec 01 10:00:00 2025\r\nX-Mozilla-Status: 0001\r\n");
        mbox.extend_from_slice(&letter(rank, &format!("{word} {rank}")));
        mbox.extend_from_slice(b"\r\n");
    }
    std::fs::write(folder.join("Inbox"), mbox)?;
    Ok(())
}

/// Une lettre inventée. Toutes portent « inventaire », et de quoi occuper un index.
pub(super) fn letter(rank: usize, subject: &str) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut filler = String::new();
    for word in 0..200 {
        let _ = write!(filler, "etagere{} ", (rank * 31 + word * 7) % 2_000);
        if word % 10 == 9 {
            filler.push_str("\r\n");
        }
    }
    format!(
        "Date: Mon, 01 Dec 2025 {:02}:{:02}:00 +0000\r\nFrom: Camille <camille@essai.invalid>\r\n\
         To: <{ME}>\r\nSubject: {subject}\r\nMessage-ID: <{rank}.{}@essai.invalid>\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n\
         inventaire du depot, {subject}\r\n{filler}\r\n",
        rank / 60 % 24,
        rank % 60,
        subject.replace(' ', "-"),
    )
    .into_bytes()
}

/// L'essai n'a rien rangé dans le trousseau : aucun compte d'essai n'y a de secret.
pub(super) fn no_secret_left(tools: &Tools) -> Result<()> {
    for entry in tools.work.read_dir_utf8()? {
        let entry = entry?;
        if !entry.path().join("index.sqlite").is_file() {
            continue;
        }
        for account in Store::open(entry.path())?.usable_accounts()? {
            for server in [account.server, account.submission].into_iter().flatten() {
                ensure!(
                    !mailauth::session::has_secret(&server.host, &server.username, "password"),
                    "un secret d'essai est dans le trousseau"
                );
            }
        }
    }
    Ok(())
}
