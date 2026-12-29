//! The runtimes that a plugin's code has in a packaged library.
//!
//! Such code expects what it has when it is built into the program: a Tokio runtime around it. A
//! library links its own Tokio, on which nothing runs. Its `switchy_async` has the host run its
//! tasks and timers, but not its sockets: these are the native backend's, which opens none on a
//! thread without a native runtime. So the library starts both, here and nowhere else: for as long
//! as a command runs, and for as long as a terminal frontend is active. Nothing starts when the
//! library is loaded.
//!
//! The host polls what is spawned through `switchy_async` or BMUX's runtime on its own threads.
//! They get both runtimes with every scope that BMUX enters for the library
//! (`bmux_plugin_runtime::rt::enter_with_scopes`).
//!
//! In a program `switchy_async` runs on Tokio, sockets included, so there is only the Tokio part.
//! The same holds for a library for Windows, whose `switchy_async` runs on its own Tokio.

use std::future::Future;

/// Both runtimes, running until this is dropped or shut down.
pub struct LibraryRuntime {
    // In the order they end: no scope enters a runtime that is gone, and blocking work that
    // `tokio` waits for can still use its sockets.
    #[cfg(bmux_plugin_dylib)]
    scopes: bmux_plugin_runtime::rt::EnteredWithScopes,
    tokio: tokio::runtime::Runtime,
    #[cfg(all(bmux_plugin_dylib, not(windows)))]
    sockets: sockets::Sockets,
    context: Context,
}

/// The runtimes to enter. It outlives them, so that a thread never holds a guard of nothing.
#[derive(Clone, Copy)]
pub struct Context {
    tokio: &'static tokio::runtime::Handle,
    #[cfg(all(bmux_plugin_dylib, not(windows)))]
    sockets: &'static switchy_async::native::runtime::Handle,
}

/// Keeps the runtimes current on this thread.
#[must_use = "the runtimes are current only while the guard lives"]
pub struct Entered {
    _tokio: tokio::runtime::EnterGuard<'static>,
    #[cfg(all(bmux_plugin_dylib, not(windows)))]
    _sockets: switchy_async::native::runtime::EnterGuard<'static>,
}

impl Context {
    /// Make the runtimes current on this thread, as code of the plugin expects.
    pub fn enter(self) -> Entered {
        Entered {
            _tokio: self.tokio.enter(),
            #[cfg(all(bmux_plugin_dylib, not(windows)))]
            _sockets: self.sockets.enter(),
        }
    }
}

impl LibraryRuntime {
    /// Start both, Tokio as `builder` has it.
    ///
    /// # Errors
    ///
    /// Returns why a thread or a poller could not start.
    pub fn start(mut builder: tokio::runtime::Builder) -> std::io::Result<Self> {
        builder.enable_all();
        #[cfg(all(bmux_plugin_dylib, not(windows)))]
        let sockets = sockets::Sockets::start()?;
        #[cfg(all(bmux_plugin_dylib, not(windows)))]
        {
            // The guard ends with the thread.
            let sockets = sockets.runtime;
            builder.on_thread_start(move || std::mem::forget(sockets.enter()));
        }
        let tokio = builder.build()?;
        let context = Context {
            // A few words for each command or frontend; what ran on the runtime ends with it.
            tokio: Box::leak(Box::new(tokio.handle().clone())),
            #[cfg(all(bmux_plugin_dylib, not(windows)))]
            sockets: sockets.runtime,
        };
        Ok(Self {
            #[cfg(bmux_plugin_dylib)]
            scopes: bmux_plugin_runtime::rt::enter_with_scopes(move || Box::new(context.enter())),
            tokio,
            #[cfg(all(bmux_plugin_dylib, not(windows)))]
            sockets,
            context,
        })
    }

    /// The runtimes, for another thread to enter.
    #[cfg(feature = "tui")]
    pub const fn context(&self) -> Context {
        self.context
    }

    /// Run `future` to its end on this thread.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let _entered = self.context.enter();
        self.tokio.block_on(future)
    }

    /// End both without waiting for blocking work.
    pub fn shutdown_background(self) {
        #[cfg(bmux_plugin_dylib)]
        drop(self.scopes);
        self.tokio.shutdown_background();
        #[cfg(all(bmux_plugin_dylib, not(windows)))]
        drop(self.sockets);
    }
}

/// The native backend's runtime, which drives the sockets of `switchy_async` in a library.
#[cfg(all(bmux_plugin_dylib, not(windows)))]
mod sockets {
    use switchy_async::GenericRuntime as _;
    use switchy_async::native::runtime::{Handle, Runtime};

    pub(super) struct Sockets {
        pub(super) runtime: &'static Handle,
        /// Dropped to end the thread that drives the runtime.
        _end: tokio::sync::oneshot::Sender<()>,
    }

    impl Sockets {
        pub(super) fn start() -> std::io::Result<Self> {
            let runtime = Runtime::new();
            let handle = runtime.handle();
            let (end, ended) = tokio::sync::oneshot::channel::<()>();
            std::thread::Builder::new()
                .name("bcode-library-sockets".to_owned())
                .spawn(move || {
                    let _ = runtime.block_on(ended);
                    runtime.shutdown_background();
                })?;
            Ok(Self {
                runtime: Box::leak(Box::new(handle)),
                _end: end,
            })
        }
    }
}
