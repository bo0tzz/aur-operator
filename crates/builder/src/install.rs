//! Installs the build dependencies with libalpm, as `pacman -Syu --needed
//! --noconfirm` would.

use std::io::{PipeWriter, Write};

use alpm::{Alpm, Error, Event, LogLevel, Question, TransFlag};
use anyhow::{Context, Result, anyhow};

pub fn install(deps: &[String], mut log: PipeWriter) -> Result<()> {
    let conf = pacmanconf::Config::new().context("reading pacman.conf")?;
    let mut alpm = alpm_utils::alpm_with_conf(&conf).context("setting up libalpm")?;
    // alpm-utils doesn't apply IgnoreGroup.
    alpm.set_ignoregroups(conf.ignore_group.iter())?;
    let mut cb_log = log.try_clone()?;
    alpm.set_log_cb((), move |level, msg, _| {
        if level.intersects(LogLevel::ERROR | LogLevel::WARNING) {
            let _ = write!(cb_log, "{msg}");
        }
    });
    let mut event_log = log.try_clone()?;
    alpm.set_event_cb((), move |event, _| {
        if let Event::ScriptletInfo(info) = event.event() {
            let _ = write!(event_log, "{}", info.line());
        }
    });
    alpm.set_question_cb((), answer);

    alpm.syncdbs_mut()
        .update(false)
        .context("refreshing the sync databases")?;
    alpm.trans_init(TransFlag::NEEDED).context("starting the transaction")?;
    let result = transaction(&mut alpm, deps, &mut log);
    let released = alpm.trans_release().context("ending the transaction");
    result.and(released)
}

fn transaction(alpm: &mut Alpm, deps: &[String], log: &mut PipeWriter) -> Result<()> {
    alpm.sync_sysupgrade(false).context("upgrading the system")?;
    for dep in deps {
        let pkg = alpm
            .syncdbs()
            .find_satisfier(dep.as_str())
            .ok_or_else(|| anyhow!("no package in the sync databases provides {dep}"))?;
        match alpm.trans_add_pkg(pkg) {
            Ok(()) => {}
            Err(err) if err.error == Error::TransDupTarget => {}
            Err(err) => return Err(anyhow!("adding {} for {dep}: {}", pkg.name(), err.error)),
        }
    }
    alpm.trans_prepare().map_err(|err| anyhow!("{err}"))?;
    let targets: Vec<String> = alpm
        .trans_add()
        .iter()
        .map(|p| format!("{}-{}", p.name(), p.version()))
        .collect();
    if targets.is_empty() {
        writeln!(log, "nothing to install")?;
        return Ok(());
    }
    writeln!(log, "installing: {}", targets.join(" "))?;
    alpm.trans_commit().map_err(|err| anyhow!("{err}"))?;
    Ok(())
}

/// The answers `pacman --noconfirm` gives.
fn answer(question: alpm::AnyQuestion, _: &mut ()) {
    match question.question() {
        Question::InstallIgnorepkg(mut q) => q.set_install(true),
        Question::Replace(q) => q.set_replace(true),
        Question::Conflict(mut q) => q.set_remove(false),
        Question::Corrupted(mut q) => q.set_remove(true),
        Question::RemovePkgs(mut q) => q.set_skip(false),
        Question::SelectProvider(mut q) => q.set_index(0),
        Question::ImportKey(mut q) => q.set_import(true),
    }
}
