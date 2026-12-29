//! Games grapple installs itself (grapple-games): the current build's program, with the link to grapple in its
//! environment. They are native programs on every system.

use crate::error::{LaunchError, Result};
use crate::manual::wrap_native;
use crate::paths;
use crate::plan::{LaunchPlan, PlanArg};
use crate::proc::Matcher;
use crate::settings::LaunchSettings;
use crate::spawn::spawn_detached;
use crate::strategy::{BoxFuture, LaunchStrategy, STEP_STARTING, StartCtx, Started};
use grapple_core::{Game, GameId};
use grapple_games::installed;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

type OpenLink = dyn Fn(&GameId) -> std::io::Result<BTreeMap<String, String>> + Send + Sync;

/// Opens a game's link just before it starts and returns the variables that tell the game about it
/// ([`grapple_games::link::Link::env`]). The app keeps the other end.
#[derive(Clone)]
pub struct LinkOpener(Arc<OpenLink>);

impl LinkOpener {
    pub fn new(f: impl Fn(&GameId) -> std::io::Result<BTreeMap<String, String>> + Send + Sync + 'static) -> Self {
        LinkOpener(Arc::new(f))
    }
}

impl fmt::Debug for LinkOpener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LinkOpener")
    }
}

pub struct GrappleStrategy {
    pub settings: LaunchSettings,
    pub path_var: String,
}

impl GrappleStrategy {
    pub fn new(settings: LaunchSettings) -> Self {
        GrappleStrategy { settings, path_var: crate::env::child_path() }
    }

    /// The start, without the link's variables (they carry a key, and a plan may be printed).
    pub fn plan(&self, game: &Game) -> Result<LaunchPlan> {
        let gone = |detail: String| LaunchError::Missing { what: "the game", detail };
        let dir = game.install_dir.as_deref().ok_or_else(|| gone(format!("{} is not installed", game.name)))?;
        let cur = installed::current(dir).ok_or_else(|| gone(dir.display().to_string()))?;
        // An id and a folder that do not belong together would start the wrong game.
        if cur.game != game.id.store_id() {
            return Err(LaunchError::Config(format!("{} holds another game", dir.display())));
        }
        if let Some(f) = installed::missing(dir, &cur).first() {
            return Err(gone(cur.build_dir(dir).join(f).display().to_string()));
        }
        let want = self.settings.wrappers.get(&game.id).copied().unwrap_or_default();
        let gamemode = crate::gamemode::choose(want.gamemode, &self.path_var);
        let register = match &gamemode {
            crate::gamemode::Via::Register(bin) => Some(bin.clone()),
            _ => None,
        };
        let mangohud = if want.mangohud { paths::which_in("mangohud", &self.path_var) } else { None };
        let (mut argv, mut notes) = (Vec::new(), vec![format!("build {}", cur.build)]);
        wrap_native(&mut argv, gamemode, mangohud, want.mangohud, &mut notes);
        argv.push(cur.program(dir).to_string_lossy().into_owned());
        argv.extend(self.settings.grapple_args.get(&game.id).into_iter().flatten().cloned());
        let program = argv.remove(0);
        Ok(LaunchPlan {
            program,
            args: argv.into_iter().map(PlanArg::Lit).collect(),
            env: BTreeMap::from([("GRAPPLE_GAME".to_string(), game.id.0.clone())]),
            cwd: Some(cur.build_dir(dir)),
            notes,
            gamemode: register,
        })
    }
}

impl LaunchStrategy for GrappleStrategy {
    fn name(&self) -> &'static str {
        "grapple"
    }

    fn start<'a>(&'a self, game: &'a Game, ctx: &'a StartCtx) -> BoxFuture<'a, Result<Started>> {
        Box::pin(async move {
            let plan = self.plan(game)?;
            ctx.step(STEP_STARTING, false).await;
            let mut env = plan.env.clone();
            if let Some(LinkOpener(open)) = &self.settings.grapple_link {
                match open(&game.id) {
                    Ok(vars) => env.extend(vars),
                    // The game plays without grapple too.
                    Err(e) => tracing::warn!("{}: no link: {e}", game.name),
                }
            }
            let log = ctx.log_dir.join(format!("grapple-{}.log", game.id.store_id()));
            let spawned = spawn_detached(&plan.program, &plan.resolve_args(None), &env, plan.cwd.as_deref(), Some(&log), &ctx.proc)?;
            Ok(Started {
                matcher: Matcher { game: game.id.clone(), root: Some((spawned.pid, spawned.starttime)) },
                child_exit: Some(spawned.exit),
                appear_timeout: Duration::from_secs(30),
                min_alive: Duration::from_millis(1500),
                log: Some(log),
                final_step: STEP_STARTING,
                umu_log: false,
                gamemode: plan.gamemode.map(|bin| crate::gamemode::Request { bin, windows: false }),
            })
        })
    }
}
