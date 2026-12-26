use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::amx::{Amx, Interpreter};
use crate::codegen::{Draft, MachineCode};
use crate::jit::{Jit, Summary};
use crate::platform::lower_priority;
use crate::server::log;

const MAX_THREADS: usize = 4;
const FIRST_RECOMPILE_DELAY: Duration = Duration::from_secs(1);
const DRAFT_TIME_PER_TICK: Duration = Duration::from_micros(250);

pub struct Plugin {
    interpreter: Interpreter,
    scripts: Vec<LoadedScript>,
}

struct LoadedScript {
    amx: *mut Amx,
    running: Option<Box<Jit>>,
    compiling: Option<JoinHandle<(Box<Jit>, Summary)>>,
    filling: Option<JoinHandle<Vec<MachineCode>>>,
    freeing: Option<JoinHandle<()>>,
    started: Option<Instant>,
    delay: Duration,
    has_failed: bool,
}

impl Plugin {
    pub fn new(interpreter: Interpreter) -> Self {
        Self { interpreter, scripts: Vec::new() }
    }

    pub fn add(&mut self, amx: *mut Amx) {
        self.scripts.push(LoadedScript {
            amx,
            running: None,
            compiling: None,
            filling: None,
            freeing: None,
            started: None,
            delay: FIRST_RECOMPILE_DELAY,
            has_failed: false,
        });
    }

    pub unsafe fn remove(&mut self, amx: *mut Amx) {
        let Some(index) = self.scripts.iter().position(|script| script.amx == amx) else {
            return;
        };
        let mut script = self.scripts.swap_remove(index);
        drop(script.compiling.take().map(JoinHandle::join));
        drop(script.filling.take().map(JoinHandle::join));
        script.stop();
        drop(script.freeing.take().map(JoinHandle::join));
    }

    pub unsafe fn tick(&mut self) {
        for script in &mut self.scripts {
            script.tick(self.interpreter);
        }
    }
}

impl LoadedScript {
    unsafe fn tick(&mut self, interpreter: Interpreter) {
        if self.filling.as_ref().is_some_and(|worker| !worker.is_finished()) {
            return;
        }
        let codes = self.filling.take().and_then(|worker| worker.join().ok());
        if let Some((jit, codes)) = self.running.as_mut().zip(codes) {
            jit.add_drafted(codes);
        }

        if let Some(worker) = self.compiling.take_if(|worker| worker.is_finished()) {
            self.finish(worker);
        } else if self.is_due() {
            self.compile(interpreter);
        } else {
            self.fill();
        }
    }

    fn fill(&mut self) {
        let drafts =
            self.running.as_mut().map(|jit| jit.draft(DRAFT_TIME_PER_TICK)).unwrap_or_default();
        if drafts.is_empty() {
            return;
        }
        self.filling = Some(thread::spawn(|| {
            lower_priority();

            drafts.into_iter().map(Draft::assemble).collect()
        }));
    }

    fn is_due(&self) -> bool {
        let is_new_or_outdated = self.running.as_ref().is_none_or(|jit| jit.is_outdated());
        let has_waited = self.started.is_none_or(|started| started.elapsed() >= self.delay);
        !self.has_failed && self.compiling.is_none() && is_new_or_outdated && has_waited
    }

    unsafe fn compile(&mut self, interpreter: Interpreter) {
        let mut jit = match &mut self.running {
            Some(jit) => jit.renewed(),
            None => Jit::new(self.amx, interpreter),
        };
        let threads = thread::available_parallelism().map_or(1, |count| count.get() / 2);
        if self.started.replace(Instant::now()).is_some() {
            self.delay *= 2;
        }
        self.compiling = Some(thread::spawn(move || {
            lower_priority();

            let summary = jit.compile(threads.clamp(1, MAX_THREADS), 0);
            (jit, summary)
        }));
    }

    unsafe fn finish(&mut self, worker: JoinHandle<(Box<Jit>, Summary)>) {
        let Ok((mut jit, summary)) = worker.join() else {
            self.has_failed = true;
            return log("could not compile a script, which stays interpreted");
        };
        jit.catch_up(self.running.as_deref());
        self.stop();
        jit.install();
        self.running = Some(jit);
        log(&summary.to_string());
    }

    unsafe fn stop(&mut self) {
        if let Some(mut jit) = self.running.take() {
            jit.uninstall();
            self.freeing = Some(thread::spawn(|| drop(jit)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Machine, INTERPRETED, INTERPRETER};

    fn wait(plugin: &mut Plugin) {
        let started = Instant::now();
        while plugin.scripts[0].running.as_ref().is_none_or(|jit| jit.is_outdated()) {
            assert!(started.elapsed() < Duration::from_secs(20), "the script was not compiled");
            unsafe { plugin.tick() };
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn compiles_in_the_background() {
        let mut machine = Machine::new("proc\n load.s.pri 12\n shl.c.pri 1\n retn");
        let code = machine.code().to_vec();
        let mut plugin = Plugin::new(INTERPRETER);
        plugin.add(&mut *machine.amx);
        assert_eq!(machine.call(&[21]), Err(INTERPRETED));
        wait(&mut plugin);
        assert_eq!(machine.call(&[21]), Ok(42));

        unsafe { plugin.remove(&mut *machine.amx) };
        assert_eq!(machine.code(), code);
        assert!(plugin.scripts.is_empty());
    }

    #[test]
    fn compiles_what_ran_without_code() {
        let mut machine = Machine::new("proc\n load.s.pri 12\n stor.pri -8\n const.pri 1\n retn");
        let mut plugin = Plugin::new(INTERPRETER);
        plugin.add(&mut *machine.amx);
        wait(&mut plugin);
        plugin.scripts[0].delay = Duration::MAX;
        assert_eq!(machine.call(&[7]), Ok(7));

        let started = Instant::now();
        while plugin.scripts[0].running.as_ref().is_some_and(|jit| jit.code_for(8).is_none()) {
            assert!(started.elapsed() < Duration::from_secs(20), "the function was not compiled");
            unsafe { plugin.tick() };
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(machine.call(&[7]), Ok(7));
    }

    #[test]
    fn compiles_again_after_changes() {
        let mut machine = Machine::new("proc\n load.s.pri 12\n stor.pri -8\n const.pri 1\n retn");
        let mut plugin = Plugin::new(INTERPRETER);
        plugin.add(&mut *machine.amx);
        wait(&mut plugin);
        assert_eq!(machine.call(&[7]), Ok(7));
        wait(&mut plugin);
        assert_eq!(machine.call(&[7]), Ok(7));
    }
}
