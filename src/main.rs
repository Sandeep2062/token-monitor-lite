use anyhow::Result;
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedPixelBuffer, VecModel};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use token_monitor_lite::application::{
    ApplicationCommand, ApplicationError, ApplicationService, ApplicationSubmitError,
};
use token_monitor_lite::discovery::{HostPaths, resolve_paths};
use token_monitor_lite::pricing::{self, PricingCatalog};
use token_monitor_lite::tray;
use token_monitor_lite::ui::{
    AliasRow, ChoiceRow, ColorRow, CustomPriceRow, HeatCell, HeatmapRow, HomeModuleRow,
    ImportReportRow, ModelRow, MonthRow, SessionRow, SettingsClientRow, SettingsSourceRow,
    SourceHealthRow, SourceSeverity, SubscriptionRow, TrendRow, UiController, UiPresentation,
};
use token_monitor_lite::update::{self, InstallOutcome, UpdateCheck, UpdatePlatform};
use token_monitor_lite::window::{RenderState, Stacking, render_state, scaled_size, should_render};

slint::include_modules!();

fn main() -> Result<()> {
    let paths = HostPaths::current();
    let update_root = paths
        .as_ref()
        .ok()
        .and_then(|paths| resolve_paths(paths).ok())
        .map(|resolved| resolved.native.root().to_path_buf());
    let application = paths
        .map_err(|_| StartupState::HostUnavailable)
        .and_then(|paths| ApplicationService::bootstrap(paths).map_err(StartupState::Application));
    run(application, update_root)
}

enum StartupState {
    HostUnavailable,
    Application(ApplicationError),
}

fn run(
    application: Result<ApplicationService, StartupState>,
    update_root: Option<PathBuf>,
) -> Result<()> {
    let window = AppWindow::new()?;
    let mut initial_controller = UiController::new();
    let (pricing_catalog, _) = PricingCatalog::load_or_bundled(update_root.as_deref());
    initial_controller.set_pricing_catalog(pricing_catalog);
    let application = match application {
        Ok(application) => {
            if let Ok(snapshot) = application.snapshot() {
                initial_controller.accept_application_snapshot(snapshot);
            }
            Some(application)
        }
        Err(state) => {
            initial_controller.set_startup_notice(startup_notice(&state));
            None
        }
    };
    // Create the tray before the first presentation so a tray that could not be
    // created is never advertised as a way back to a hidden window. It is only
    // constructed where it can actually be shown: on Linux the backend connects
    // to the session bus, and doing that without one holds up startup before the
    // window is ever mapped.
    let tray_capable = tray::tray_capable();
    let tray = if tray_capable {
        TrayIcon::new().ok().map(std::rc::Rc::new)
    } else {
        None
    };
    let tray_capable = tray.is_some();
    initial_controller.set_tray_available(tray_capable);
    let controller = Arc::new(Mutex::new(initial_controller));

    // The window policy: position, size, stacking. Applied once here and again
    // whenever a save changes it. `visibility` tracks whether the user hid the
    // window, so the render timer can stop while it is not on screen.
    // The global shortcut: the backend for this session and the chord currently
    // held. A `None` guard means no chord is captured. Registration happens on the
    // delivery pass below, once a save has committed, so an abandoned draft never
    // grabs a key.
    let shortcut_backend: Rc<dyn token_monitor_lite::shortcut::ShortcutBackend> =
        Rc::from(token_monitor_lite::shortcut::for_current_session());
    let active_shortcut: Rc<RefCell<Option<Box<dyn token_monitor_lite::shortcut::ShortcutGuard>>>> =
        Rc::new(RefCell::new(None));
    let tray_state = RefCell::new(None::<(String, String, String)>);
    if let Some(tray_handle) = tray.as_ref() {
        let tray = tray_handle.as_ref();
        // Without a status-notifier host the icon cannot be shown, so do not ask
        // the backend to register one: nothing may depend on an invisible icon.
        tray.set_shown(tray_capable);
        sync_tray(tray, &tray_state, &presentation(&controller));
        // Slint's Linux tray backend invokes these callbacks from its own D-Bus
        // thread. A Slint window must be touched on the event-loop thread, so
        // each handler posts an empty closure and looks the delivery pass up
        // there — the same thread-local pattern the publish observer uses. The
        // closure stays `Send` because it captures nothing.
        {
            tray.on_open_window(|| {
                let _ = slint::invoke_from_event_loop(|| {
                    DELIVERY.with(|slot| {
                        if let Some(delivery) = slot.borrow().as_ref() {
                            delivery.show_window();
                        }
                    });
                });
            });
        }
        {
            tray.on_toggle_window(|| {
                let _ = slint::invoke_from_event_loop(|| {
                    DELIVERY.with(|slot| {
                        if let Some(delivery) = slot.borrow().as_ref() {
                            delivery.toggle_window();
                        }
                    });
                });
            });
        }
        {
            tray.on_refresh_now(|| {
                let _ = slint::invoke_from_event_loop(|| {
                    DELIVERY.with(|slot| {
                        if let Some(delivery) = slot.borrow().as_ref() {
                            delivery.refresh_now();
                        }
                    });
                });
            });
        }
        {
            tray.on_quit_app(|| {
                let _ = slint::invoke_from_event_loop(|| {
                    DELIVERY.with(|slot| {
                        if let Some(delivery) = slot.borrow().as_ref() {
                            delivery.quit_app();
                        }
                    });
                });
            });
        }
    }
    let pricing_handle = update_root.as_ref().map(|root| {
        let weak = window.as_weak();
        let controller = controller.clone();
        pricing::spawn(root.clone(), move |catalog| {
            let weak = weak.clone();
            let controller = controller.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Ok(mut controller) = controller.lock() {
                    controller.set_pricing_catalog(catalog);
                }
                if let Some(window) = weak.upgrade() {
                    apply_presentation(&window, presentation(&controller));
                }
            });
        })
    });

    // The limits lane. It owns the probe source even when no provider is
    // enabled yet, so a credential saved in Settings can start the worker
    // without restarting the application. Until then no thread is started, no
    // probe is scheduled and nothing touches the network. The worker blocks on a
    // condition variable until a probe is due; it does not poll.
    let limits: Option<Rc<RefCell<LimitsCoordinator>>> = application.as_ref().map(|application| {
        use token_monitor_lite::limits::collector::CredentialTickets;
        let credentials = Arc::new(application.credentials());
        let now_ms = limits_now_ms();
        // One ticket allocator for the whole lane, seeded above the application's
        // own counter so a probe read can never look stale to a settings write.
        let tickets = CredentialTickets::new(1_000_000);
        let source = Arc::new(token_monitor_lite::limits::bridge::CollectorSource::new(
            credentials.clone(),
            tickets.clone(),
        ));
        let settings = application
            .snapshot()
            .ok()
            .map(|snapshot| snapshot.provider_settings.clone())
            .unwrap_or_default();
        source.update_settings(settings.to_probe_settings(now_ms));
        let mut scheduler = token_monitor_lite::limits::scheduler::Scheduler::new(
            token_monitor_lite::limits::scheduler::INTERVAL_MS,
        );
        let mut enabled = 0_usize;
        let configured = application
            .snapshot()
            .ok()
            .and_then(|snapshot| snapshot.settings.limit_providers.clone());
        for provider in token_monitor_lite::limits::seeding::active_limit_providers(
            configured.as_deref(),
            &token_monitor_lite::limits::bridge::provider_ids(),
        ) {
            if token_monitor_lite::limits::bridge::should_probe(
                credentials.as_ref(),
                provider,
                &tickets,
            ) {
                scheduler.enable(provider, now_ms);
                enabled += 1;
            }
        }
        let worker = (enabled > 0).then(|| {
            spawn_limits_worker(
                scheduler,
                source.clone(),
                window.as_weak(),
                controller.clone(),
            )
        });
        Rc::new(RefCell::new(LimitsCoordinator {
            source,
            worker,
            tickets,
            last_probe_seq: 0,
            credentials,
            settings,
        }))
    });

    // `Delivery` owns the visibility cell and the tray state, so the window policy
    // and the pass that reads them cannot disagree about either.
    let delivery = Rc::new(Delivery::new(
        &window,
        &controller,
        &tray,
        &limits,
        &application,
        shortcut_backend,
        active_shortcut,
    ));
    apply_window_policy(&window, &controller, delivery.visibility.as_ref());
    apply_presentation(&window, presentation(&controller));
    *tray_state.borrow_mut() = delivery.tray_state.borrow().clone();
    if let Some(tray_handle) = tray.as_ref() {
        let tray = tray_handle.as_ref();
        {
            let weak = window.as_weak();
            let controller = controller.clone();
            let delivery = Rc::clone(&delivery);
            tray.on_open_window(move || {
                if let Some(window) = weak.upgrade() {
                    if let Ok(mut controller) = controller.lock() {
                        controller.set_window_hidden(false);
                    }
                    apply_window_policy(&window, &controller, delivery.visibility.as_ref());
                }
            });
        }
        {
            let weak = window.as_weak();
            let controller = controller.clone();
            let delivery = Rc::clone(&delivery);
            tray.on_toggle_window(move || {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let hidden = !window.window().is_visible();
                if let Ok(mut controller) = controller.lock() {
                    controller.set_window_hidden(hidden);
                }
                apply_window_policy(&window, &controller, delivery.visibility.as_ref());
            });
        }
    }

    // The delivery pass is driven by the application, not by a timer.
    //
    // A publish posts one wakeup to Slint's event loop and the pass runs once.
    // There is no repeating tick on the normal path, so an idle window costs
    // nothing: no timer firing, no loop iteration, no counter load. Repeated
    // publishes before the loop reaches us collapse, so a rescan committing a
    // hundred sources still repaints once.
    //
    // A slow single-shot safety net remains: a lost wakeup would otherwise freeze
    // the UI silently, which is far worse than one wakeup every half minute. It
    // re-arms only after firing.
    if let Some(application) = application.as_ref() {
        // The observer runs on the worker thread and must be `Send`, but the owner
        // of the window is an `Rc` that lives on the event-loop thread. So the
        // observer posts a closure that *looks the delivery up on the event-loop
        // thread* where it is allowed to exist. Only the thread-local lookup
        // crosses the boundary; nothing else does.
        let _ = slint::invoke_from_event_loop(|| {});
        application.set_observer(Arc::new(|| {
            let _ = slint::invoke_from_event_loop(|| {
                DELIVERY.with(|slot| {
                    if let Some(delivery) = slot.borrow().as_ref() {
                        delivery.deliver();
                    }
                });
            });
        }));
        DELIVERY.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&delivery)));

        // A pass right away, so the window paints the snapshot that already exists.
        // The application may have published before this registration — the first
        // scan often completes first — and an event-driven UI would otherwise show
        // the persisted state until the next publish.
        // Already on the event-loop thread here, so this is a direct call rather
        // than a posted closure — and it must be, because the `Rc` cannot cross.
        delivery.deliver();
        // The safety net: a single-shot timer that re-arms itself. The timer and
        // the closure that arms it are kept together so the loop lives as long as
        // the window, and neither outlives it.
        let safety = Rc::new(SafetyNet {
            timer: slint::Timer::default(),
            delivery: Rc::clone(&delivery),
        });
        safety.arm();
    }

    {
        // The folder picker. `rfd` blocks on the dialog, and Slint's event loop is
        // the one thread that must not block, so the dialog runs on its own thread
        // and the result comes back through the event loop.
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_export_folder_pick(move || {
            let weak = weak.clone();
            let controller = controller.clone();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .set_title("Choose an export folder")
                    .pick_folder();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    if let Some(folder) = picked {
                        if let Ok(mut controller) = controller.lock() {
                            controller.set_export_folder(&folder.to_string_lossy());
                            controller.set_export_notice(
                                "Folder chosen. Press Save to keep it, or Export now.",
                            );
                        }
                    } else {
                        if let Ok(mut controller) = controller.lock() {
                            controller.set_export_notice("No folder chosen.");
                        }
                    }
                    apply_presentation(&window, presentation(&controller));
                });
            });
        });
    }
    {
        // Turning auto-export on or off. The value goes through the draft, so the
        // existing revision CAS decides when it is actually persisted.
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_export_folder_changed(move |folder| {
            if let Ok(mut controller) = controller.lock() {
                controller.set_export_folder(&folder);
                controller.set_export_notice(if folder.is_empty() {
                    "Auto-export off. Press Save to keep this."
                } else {
                    "Auto-export on. Press Save to keep this."
                });
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        let application = application.clone();
        window.on_export_now(move || {
            let Some(application) = application.as_ref() else {
                return;
            };
            // The committed folder is what an explicit export writes to; an
            // unsaved draft must not silently become the target.
            let folder = application.snapshot().ok().and_then(|snapshot| {
                snapshot
                    .settings
                    .export_folder
                    .clone()
                    .map(std::path::PathBuf::from)
            });
            match folder {
                Some(folder) => {
                    if let Ok(mut controller) = controller.lock() {
                        controller.set_export_notice("Exporting…");
                    }
                    if let Err(error) = application.submit(ApplicationCommand::ExportNow { folder })
                    {
                        show_submit_error(&weak, &controller, error);
                    }
                }
                None => {
                    if let Ok(mut controller) = controller.lock() {
                        controller
                            .set_export_notice("Choose a folder and press Save before exporting.");
                    }
                    if let Some(window) = weak.upgrade() {
                        apply_presentation(&window, presentation(&controller));
                    }
                }
            }
        });
    }

    // The auto-export tick. It runs on the same 60-second cadence as the
    // application's own delivery pass and asks for an attempt; the application
    // decides whether one is due and whether the payload changed, so an idle
    // machine neither probes nor rewrites a synced folder.
    let export_timer = slint::Timer::default();
    if let Some(application) = application.clone() {
        let application = application.clone();
        export_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(export_tick_seconds()),
            move || {
                let _ = application.submit(ApplicationCommand::AutoExport);
            },
        );
    }

    {
        // Appearance, currency and language choices. Each writes the draft only;
        // Save is what persists them, through the existing revision CAS.
        macro_rules! choice_handler {
            ($callback:ident, $setter:ident) => {{
                let weak = window.as_weak();
                let controller = controller.clone();
                window.$callback(move |value| {
                    if let Ok(mut controller) = controller.lock() {
                        controller.$setter(&value);
                    }
                    if let Some(window) = weak.upgrade() {
                        apply_presentation(&window, presentation(&controller));
                    }
                });
            }};
        }
        macro_rules! text_handler {
            ($callback:ident, $setter:ident) => {{
                let weak = window.as_weak();
                let controller = controller.clone();
                window.$callback(move |value| {
                    if let Ok(mut controller) = controller.lock() {
                        controller.$setter(&value);
                    }
                    if let Some(window) = weak.upgrade() {
                        apply_presentation(&window, presentation(&controller));
                    }
                });
            }};
        }
        macro_rules! bool_handler {
            ($callback:ident, $setter:ident) => {{
                let weak = window.as_weak();
                let controller = controller.clone();
                window.$callback(move |value| {
                    if let Ok(mut controller) = controller.lock() {
                        controller.$setter(value);
                    }
                    if let Some(window) = weak.upgrade() {
                        apply_presentation(&window, presentation(&controller));
                    }
                });
            }};
        }
        choice_handler!(on_theme_changed, set_theme);
        choice_handler!(on_density_changed, set_density);
        choice_handler!(on_motion_changed, set_motion);
        choice_handler!(on_currency_changed, set_currency);
        choice_handler!(on_language_changed, set_language);
        choice_handler!(on_rate_mode_changed, set_rate_mode);
        choice_handler!(on_units_changed, set_units);
        choice_handler!(on_window_behavior_changed, set_window_behavior);
        choice_handler!(on_tray_content_changed, set_tray_content);
        choice_handler!(on_alias_grouping_changed, set_alias_grouping);
        choice_handler!(on_limits_refresh_mode_changed, set_limits_refresh_mode);
        text_handler!(on_currency_rate_changed, set_currency_rate);
        text_handler!(on_window_shortcut_changed, set_window_shortcut);
        {
            let weak = window.as_weak();
            let controller = controller.clone();
            let config_home = config_home_for_autostart();
            window.on_start_at_login_changed(move |enabled| {
                if let Ok(mut controller) = controller.lock() {
                    controller.set_start_at_login(enabled);
                }
                // Apply to the OS now, and record what it actually did. The draft
                // still needs Save, but autostart is an OS state, so asking for it
                // and reporting failure is more honest than a silent no-op.
                let applied = apply_autostart(&config_home, enabled);
                if let Ok(mut controller) = controller.lock() {
                    controller.set_start_at_login_applied(applied);
                }
                if let Some(window) = weak.upgrade() {
                    apply_presentation(&window, presentation(&controller));
                }
            });
        }
        bool_handler!(on_tray_mode_changed, set_tray_mode);
        bool_handler!(on_limits_enabled_changed, set_limits_enabled);
        bool_handler!(on_show_limit_used_changed, set_show_limit_used);
        bool_handler!(on_mask_limit_emails_changed, set_mask_limit_emails);
        {
            let weak = window.as_weak();
            let controller = controller.clone();
            window.on_home_module_moved(move |id, delta| {
                if let Ok(mut controller) = controller.lock() {
                    controller.move_home_module(&id, delta);
                }
                if let Some(window) = weak.upgrade() {
                    apply_presentation(&window, presentation(&controller));
                }
            });
        }
        {
            let weak = window.as_weak();
            let controller = controller.clone();
            window.on_home_module_toggled(move |id| {
                if let Ok(mut controller) = controller.lock() {
                    controller.toggle_home_module(&id);
                }
                if let Some(window) = weak.upgrade() {
                    apply_presentation(&window, presentation(&controller));
                }
            });
        }
        {
            let weak = window.as_weak();
            let controller = controller.clone();
            window.on_theme_color_changed(move |key, value| {
                if let Ok(mut controller) = controller.lock() {
                    controller.set_theme_color(&key, &value);
                }
                if let Some(window) = weak.upgrade() {
                    apply_presentation(&window, presentation(&controller));
                }
            });
        }
        {
            let weak = window.as_weak();
            let controller = controller.clone();
            window.on_background_opacity_changed(move |value| {
                if let Ok(mut controller) = controller.lock() {
                    controller.set_background_opacity(value);
                }
                if let Some(window) = weak.upgrade() {
                    apply_presentation(&window, presentation(&controller));
                }
            });
        }
        {
            let weak = window.as_weak();
            let controller = controller.clone();
            window.on_limits_refresh_seconds_changed(move |value| {
                if let Ok(mut controller) = controller.lock() {
                    let seconds = u64::try_from(value).unwrap_or(0);
                    controller.set_limits_refresh_seconds(seconds);
                }
                if let Some(window) = weak.upgrade() {
                    apply_presentation(&window, presentation(&controller));
                }
            });
        }
    }

    {
        let application = application.clone();
        let weak_tray = tray.as_ref().map(std::rc::Rc::downgrade);
        // Held until the window closes: dropping the coordinator stops its worker.
        let limits = limits.clone();
        let controller_for_close = controller.clone();
        window.window().on_close_requested(move || {
            let _holds_limits = &limits;
            let hides_to_tray = tray_capable
                && application.as_ref().is_some_and(|application| {
                    application
                        .snapshot()
                        .is_ok_and(|snapshot| snapshot.settings.close_to_tray)
                });
            if hides_to_tray {
                // The window is hidden but the application keeps running. The
                // render gate must stop drawing, or a hidden window keeps painting.
                if let Ok(mut controller) = controller_for_close.lock() {
                    controller.set_window_hidden(true);
                }
                return CloseRequestResponse::HideWindow;
            }
            if let Some(tray) = weak_tray.as_ref().and_then(std::rc::Weak::upgrade) {
                tray.set_shown(false);
            }
            let _ = slint::quit_event_loop();
            CloseRequestResponse::HideWindow
        });
    }

    {
        let weak = window.as_weak();
        window.on_navigate(move |view| {
            if let Some(window) = weak.upgrade() {
                window.set_active_view(view);
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_search_changed(move |query| {
            if let Ok(mut controller) = controller.lock() {
                controller.set_search(&query);
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_period_changed(move |index| {
            if let Ok(mut controller) = controller.lock() {
                controller.set_period_index(usize::try_from(index).unwrap_or(0));
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_previous_page(move || {
            if let Ok(mut controller) = controller.lock() {
                controller.previous_page();
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_next_page(move || {
            if let Ok(mut controller) = controller.lock() {
                controller.next_page();
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_select_session(move |key| {
            let selected = controller
                .lock()
                .is_ok_and(|mut controller| controller.select_session(&key));
            if selected && let Some(window) = weak.upgrade() {
                window.set_active_view(1);
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_clear_session_selection(move || {
            if let Ok(mut controller) = controller.lock() {
                controller.clear_session_selection();
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    let update_available = Arc::new(Mutex::new(None::<UpdateCheck>));
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        let available = update_available.clone();
        window.on_check_updates(move || {
            begin_update_check(weak.clone(), controller.clone(), available.clone());
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        let available = update_available.clone();
        let root = update_root.clone();
        window.on_install_update(move || {
            begin_update_install(
                weak.clone(),
                controller.clone(),
                available.clone(),
                root.clone(),
            );
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        let available = update_available.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            let _ = slint::invoke_from_event_loop(move || {
                begin_update_check(weak, controller, available);
            });
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        let application = application.clone();
        let limits = limits.clone();
        window.on_refresh(move || {
            if let Some(application) = application.as_ref()
                && let Err(error) = application.submit(ApplicationCommand::Refresh)
            {
                show_submit_error(&weak, &controller, error);
            }
            // A person pressing Refresh is an explicit probe reason. It is not a
            // reason a hover or a focus can produce.
            if let Some(limits) = limits.as_ref()
                && let Ok(coordinator) = limits.try_borrow()
                && let Some(worker) = coordinator.worker.as_ref()
            {
                for provider in token_monitor_lite::limits::bridge::provider_ids() {
                    worker.request(provider, token_monitor_lite::limits::Trigger::Manual);
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_settings_timezone_changed(move |timezone| {
            if let Ok(mut controller) = controller.lock() {
                controller.set_settings_timezone(&timezone);
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_settings_close_to_tray_changed(move |close_to_tray| {
            if let Ok(mut controller) = controller.lock() {
                controller.set_settings_close_to_tray(close_to_tray);
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_settings_client_changed(move |client, enabled| {
            if let Ok(mut controller) = controller.lock() {
                controller.set_settings_client_enabled(&client, enabled);
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_settings_source_changed(move |source, selected| {
            if let Ok(mut controller) = controller.lock() {
                controller.set_settings_source_selected(&source, selected);
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_select_all_sources(move || {
            if let Ok(mut controller) = controller.lock() {
                controller.select_all_settings_sources();
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        let application = application.clone();
        window.on_save_settings(move || {
            let draft = controller
                .lock()
                .ok()
                .and_then(|controller| controller.settings_save_draft());
            if let (Some(application), Some(draft)) = (application.as_ref(), draft)
                && let Err(error) =
                    application.submit(ApplicationCommand::SaveSettings(Box::new(draft)))
            {
                show_submit_error(&weak, &controller, error);
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        let application = application.clone();
        window.on_cancel_settings(move || {
            let revision = controller.lock().ok().and_then(|mut controller| {
                let revision = controller.settings_draft_base_revision();
                controller.cancel_settings_draft();
                revision
            });
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
            if let (Some(application), Some(base_revision)) = (application.as_ref(), revision)
                && let Err(error) =
                    application.submit(ApplicationCommand::CancelSettings { base_revision })
            {
                show_submit_error(&weak, &controller, error);
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_select_limit_provider(move |provider| {
            if let Ok(mut controller) = controller.lock() {
                controller.select_limit_provider(&provider);
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_limit_credential_edited(move |logical_id, value| {
            if let Ok(mut controller) = controller.lock() {
                controller.set_limit_credential_field(&logical_id, &value);
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        window.on_limit_setting_edited(move |key, value| {
            if let Ok(mut controller) = controller.lock() {
                controller.set_limit_setting(&key, &value);
            }
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        let application = application.clone();
        // The command carries only a `CredentialMaterial`, whose `Debug` prints
        // `[redacted]`; the value itself lives in the keyring after the write.
        window.on_save_limit_credentials(move || {
            let command = controller.lock().ok().and_then(|mut controller| {
                match controller.save_limit_credentials_command() {
                    Ok(command) => Some(command),
                    Err(notice) => {
                        controller.set_command_notice(&notice);
                        None
                    }
                }
            });
            if let Some(window) = weak.upgrade() {
                apply_presentation(&window, presentation(&controller));
            }
            if let (Some(application), Some(command)) = (application.as_ref(), command)
                && let Err(error) = application.submit(command)
            {
                show_submit_error(&weak, &controller, error);
            }
        });
    }
    {
        let weak = window.as_weak();
        let controller = controller.clone();
        let application = application.clone();
        window.on_clear_limit_credentials(move || {
            let command = controller
                .lock()
                .ok()
                .and_then(|mut controller| controller.clear_limit_credentials_command());
            if let (Some(application), Some(command)) = (application.as_ref(), command)
                && let Err(error) = application.submit(command)
            {
                show_submit_error(&weak, &controller, error);
            }
        });
    }

    // `ComponentHandle::run` used to show the window as part of starting the
    // loop. `run_event_loop_until_quit` does not: it runs until something asks it
    // to stop, which is what keeps a hidden-to-tray window alive. The window has
    // to be mapped explicitly.
    window.show().map_err(anyhow::Error::from)?;
    let event_loop_result = slint::run_event_loop_until_quit();
    if let Some(mut handle) = pricing_handle {
        handle.stop();
    }
    drop(window);
    let shutdown_result = application.map_or(Ok(()), ApplicationService::shutdown);
    event_loop_result.map_err(anyhow::Error::from)?;
    shutdown_result.map_err(anyhow::Error::from)
}

fn startup_notice(state: &StartupState) -> &'static str {
    match state {
        StartupState::HostUnavailable => {
            "Host folders are unavailable. Configuration cannot start."
        }
        StartupState::Application(ApplicationError::Migration) => {
            "Migration requires attention. Legacy originals were not changed."
        }
        StartupState::Application(ApplicationError::StorageOpen) => {
            "Settings recovery is required. Monitoring did not start."
        }
        StartupState::Application(ApplicationError::InvalidSettings) => {
            "Saved settings are unavailable. Monitoring did not start."
        }
        StartupState::Application(_) => {
            "Application services are unavailable. Monitoring did not start."
        }
    }
}

fn show_submit_error(
    weak: &slint::Weak<AppWindow>,
    controller: &Mutex<UiController>,
    error: ApplicationSubmitError,
) {
    if let Ok(mut controller) = controller.lock() {
        controller.set_command_notice(match error {
            ApplicationSubmitError::Busy => "The application is busy. Try again shortly.",
            ApplicationSubmitError::Closed => "The application is shutting down.",
        });
    }
    if let Some(window) = weak.upgrade() {
        apply_presentation(&window, presentation(controller));
    }
}

/// How often the UI asks the application whether an auto-export is due.
///
/// One tick per minute matches the default cadence; the application owns the
/// actual interval and the does-it-change check, so this is only how often it is
/// asked. A tick that is not due costs a mutex and a comparison.
/// How often the safety net fires when no publish arrives.
///
/// The normal path is event-driven, so this is not a polling cadence: it exists
/// only so a lost wakeup cannot freeze the UI silently. 30 s keeps a frozen window
/// from lasting more than half a minute while costing one wakeup per interval.
const SAFETY_TICK_SECONDS: u64 = 30;

thread_local! {
    /// The delivery pass, reachable from a closure posted to the event loop.
    ///
    /// A `slint::invoke_from_event_loop` closure must be `Send`, so it cannot carry
    /// the `Rc<Delivery>` that owns the window. It carries nothing and looks the
    /// pass up here instead — on the thread where the `Rc` legitimately lives.
    static DELIVERY: RefCell<Option<Rc<Delivery>>> = const { RefCell::new(None) };
}

/// The self-re-arming safety net behind the delivery pass.
///
/// A `slint::Timer` cannot capture itself, so the re-arm is expressed by holding a
/// weak reference to the shared struct: when the window is gone the next arm is a
/// no-op and the chain ends.
struct SafetyNet {
    timer: slint::Timer,
    delivery: Rc<Delivery>,
}

impl SafetyNet {
    fn arm(self: &Rc<Self>) {
        self.arm_after(Duration::from_secs(SAFETY_TICK_SECONDS));
    }

    fn arm_after(self: &Rc<Self>, delay: Duration) {
        let weak = Rc::downgrade(self);
        self.timer
            .start(slint::TimerMode::SingleShot, delay, move || {
                let Some(net) = weak.upgrade() else {
                    return;
                };
                net.delivery.deliver();
                net.arm();
            });
    }
}

/// One coalesced delivery pass.
///
/// Owned by the event loop. The application's publish observer posts into it, and
/// the safety timer calls it directly, so both paths run the same code on the same
/// thread.
struct Delivery {
    window: slint::Weak<AppWindow>,
    controller: Arc<Mutex<UiController>>,
    tray: Option<Rc<TrayIcon>>,
    limits: Option<Rc<RefCell<LimitsCoordinator>>>,
    application: Option<ApplicationService>,
    shortcut_backend: Rc<dyn token_monitor_lite::shortcut::ShortcutBackend>,
    active_shortcut: Rc<RefCell<Option<Box<dyn token_monitor_lite::shortcut::ShortcutGuard>>>>,
    visibility: Rc<std::cell::Cell<RenderState>>,
    tray_state: Rc<RefCell<Option<(String, String, String)>>>,
}

impl Delivery {
    fn new(
        window: &AppWindow,
        controller: &Arc<Mutex<UiController>>,
        tray: &Option<Rc<TrayIcon>>,
        limits: &Option<Rc<RefCell<LimitsCoordinator>>>,
        application: &Option<ApplicationService>,
        shortcut_backend: Rc<dyn token_monitor_lite::shortcut::ShortcutBackend>,
        active_shortcut: Rc<RefCell<Option<Box<dyn token_monitor_lite::shortcut::ShortcutGuard>>>>,
    ) -> Self {
        let tray_state = tray
            .as_ref()
            .map(|_| RefCell::new(None::<(String, String, String)>))
            .unwrap_or_default();
        Self {
            window: window.as_weak(),
            controller: Arc::clone(controller),
            tray: tray.clone(),
            limits: limits.clone(),
            application: application.clone(),
            shortcut_backend,
            active_shortcut,
            visibility: Rc::new(std::cell::Cell::new(RenderState::Visible)),
            tray_state: Rc::new(tray_state),
        }
    }

    /// Apply the window policy after a tray action. Always runs on the event
    /// loop, which is where the `Rc`-owned delivery state lives.
    fn set_window_hidden(&self, hidden: bool) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if let Ok(mut controller) = self.controller.lock() {
            controller.set_window_hidden(hidden);
        }
        apply_window_policy(&window, &self.controller, self.visibility.as_ref());
    }

    fn show_window(&self) {
        self.set_window_hidden(false);
    }

    fn toggle_window(&self) {
        // Do not ask the backend whether the window is mapped: under some
        // compositors `is_visible()` reports false while the window is on
        // screen, which would make every toggle "show" again. The controller's
        // own flag is the state this application last applied.
        let hidden = self
            .controller
            .lock()
            .map(|controller| controller.window_hidden())
            .unwrap_or(false);
        self.set_window_hidden(!hidden);
    }

    fn refresh_now(&self) {
        let Some(application) = self.application.as_ref() else {
            return;
        };
        if let Err(error) = application.submit(ApplicationCommand::Refresh) {
            show_submit_error(&self.window, &self.controller, error);
        }
    }

    fn quit_app(&self) {
        if let Some(tray) = self.tray.as_ref() {
            tray.set_shown(false);
        }
        let _ = slint::quit_event_loop();
    }

    fn deliver(&self) {
        // A hidden window does no work at all: no snapshot, no presentation, no
        // paint. This is what makes tray-only mode near zero CPU.
        if !should_render(self.visibility.get()) {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let snapshot = self
            .application
            .as_ref()
            .and_then(|app| app.snapshot().ok());
        // Keep the global shortcut in step with the committed settings. Done here
        // so a save that never landed cannot leave a key grabbed.
        if let Some(snapshot) = snapshot.as_ref()
            && let Ok(mut controller) = self.controller.lock()
        {
            let wanted = snapshot
                .settings
                .appearance
                .window_shortcut
                .as_ref()
                .map(|shortcut| shortcut.to_string_chord());
            let held = self
                .active_shortcut
                .borrow()
                .as_ref()
                .map(|guard| guard.chord().to_owned());
            if wanted != held {
                // Release first: re-grabbing the same chord would otherwise be
                // refused by our own registry (and by the OS).
                *self.active_shortcut.borrow_mut() = None;
                if let Some(shortcut) = snapshot.settings.appearance.window_shortcut.as_ref() {
                    match self.shortcut_backend.register(shortcut) {
                        Ok(guard) => *self.active_shortcut.borrow_mut() = Some(guard),
                        Err(error) => controller.set_shortcut_notice(error.to_string()),
                    }
                } else {
                    controller.set_shortcut_notice("");
                }
            }
        }
        // A credential save or clear stamped by the application is acted on here:
        // the matching provider is enabled and probed once, or disabled and its
        // bars cleared.
        let credential_changed = match (snapshot.as_ref(), self.limits.as_ref()) {
            (Some(snapshot), Some(limits)) => apply_credential_event(
                limits,
                snapshot,
                self.window.clone(),
                self.controller.clone(),
            ),
            _ => false,
        };
        let changed = snapshot.is_some_and(|snapshot| {
            let accepted = self.controller.lock().is_ok_and(|mut controller| {
                controller.accept_application_snapshot(snapshot.clone())
            });
            // Quota rows arrive on the same application snapshot, so they are
            // applied in the same pass: no extra wake.
            let limits_changed = self.controller.lock().is_ok_and(|mut controller| {
                token_monitor_lite::limits::bridge::apply(
                    &mut controller,
                    &snapshot.limits,
                    limits_now_ms(),
                )
            });
            accepted || limits_changed
        });
        if changed || credential_changed {
            let presentation = presentation(&self.controller);
            apply_presentation(&window, presentation.clone());
            if let Some(tray) = self.tray.as_ref() {
                sync_tray(tray.as_ref(), self.tray_state.as_ref(), &presentation);
            }
        }
    }
}

fn export_tick_seconds() -> u64 {
    token_monitor_lite::export::schedule::DEFAULT_INTERVAL_SECONDS
}

/// The limits lane's shared state.
///
/// The source outlives the worker: a credential saved in Settings starts the
/// worker later, and a provider whose credential is cleared is disabled without
/// stopping the lane.
struct LimitsCoordinator {
    source: Arc<token_monitor_lite::limits::bridge::CollectorSource>,
    worker: Option<token_monitor_lite::limits::scheduler::LimitsWorker>,
    tickets: token_monitor_lite::limits::collector::CredentialTickets,
    last_probe_seq: u64,
    credentials: Arc<token_monitor_lite::credentials::CredentialService>,
    settings: token_monitor_lite::config::ProviderLimitsSettings,
}

impl LimitsCoordinator {
    /// Replace the probe settings when a save changed them.
    fn apply_settings(&mut self, settings: &token_monitor_lite::config::ProviderLimitsSettings) {
        if &self.settings == settings {
            return;
        }
        self.settings = settings.clone();
        self.source
            .update_settings(settings.to_probe_settings(limits_now_ms()));
    }
}

/// Lets the worker hold the shared source without owning it.
struct SharedProbeSource(Arc<token_monitor_lite::limits::bridge::CollectorSource>);

impl token_monitor_lite::limits::scheduler::ProbeSource for SharedProbeSource {
    fn probe(
        &self,
        provider: &str,
        deadline: token_monitor_lite::limits::ProbeDeadline,
    ) -> Vec<token_monitor_lite::limits::Attempt> {
        <token_monitor_lite::limits::bridge::CollectorSource as token_monitor_lite::limits::scheduler::ProbeSource>::probe(
            self.0.as_ref(),
            provider,
            deadline,
        )
    }
}

fn spawn_limits_worker(
    scheduler: token_monitor_lite::limits::scheduler::Scheduler,
    source: Arc<token_monitor_lite::limits::bridge::CollectorSource>,
    weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<UiController>>,
) -> token_monitor_lite::limits::scheduler::LimitsWorker {
    token_monitor_lite::limits::scheduler::LimitsWorker::spawn(
        scheduler,
        Box::new(SharedProbeSource(source)),
        Box::new(move |snapshot| {
            let weak = weak.clone();
            let controller = controller.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Ok(mut controller) = controller.lock() {
                    token_monitor_lite::limits::bridge::apply(
                        &mut controller,
                        &snapshot,
                        limits_now_ms(),
                    );
                }
                if let Some(window) = weak.upgrade() {
                    apply_presentation(&window, presentation(&controller));
                }
            });
        }),
    )
}

/// Act on a credential save or clear the application stamped.
///
/// A save enables and probes that exact provider; a clear disables it and drops
/// its bars. A provider is never substituted for another: the event names one.
fn apply_credential_event(
    limits: &Rc<RefCell<LimitsCoordinator>>,
    snapshot: &token_monitor_lite::application::ApplicationSnapshot,
    weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<UiController>>,
) -> bool {
    let Ok(mut coordinator) = limits.try_borrow_mut() else {
        return false;
    };
    coordinator.apply_settings(&snapshot.provider_settings);
    let Some((seq, provider)) = snapshot.credential_probe_event.as_ref() else {
        return false;
    };
    if *seq <= coordinator.last_probe_seq {
        return false;
    }
    coordinator.last_probe_seq = *seq;
    let configured = token_monitor_lite::limits::bridge::should_probe(
        coordinator.credentials.as_ref(),
        provider,
        &coordinator.tickets,
    );
    if configured {
        let now_ms = limits_now_ms();
        if coordinator.worker.is_none() {
            let mut scheduler = token_monitor_lite::limits::scheduler::Scheduler::new(
                token_monitor_lite::limits::scheduler::INTERVAL_MS,
            );
            scheduler.enable(provider, now_ms);
            coordinator.worker = Some(spawn_limits_worker(
                scheduler,
                coordinator.source.clone(),
                weak,
                controller.clone(),
            ));
        }
        if let Some(worker) = coordinator.worker.as_ref() {
            worker.enable(provider, now_ms);
            worker.request(
                provider,
                token_monitor_lite::limits::Trigger::CredentialSaved,
            );
        }
        false
    } else {
        let Some(worker) = coordinator.worker.as_ref() else {
            return false;
        };
        let cleared = worker.disable_and_clear(provider);
        let snapshot = worker.snapshot();
        let applied = controller.lock().is_ok_and(|mut controller| {
            token_monitor_lite::limits::bridge::apply(&mut controller, &snapshot, limits_now_ms())
        });
        cleared || applied
    }
}

/// Wall clock for the limits lane.
fn limits_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

fn presentation(controller: &Mutex<UiController>) -> UiPresentation {
    controller.lock().map_or_else(
        |_| UiController::new().presentation(),
        |value| value.presentation(),
    )
}

/// Push the palette, density and motion into the `Theme` global, and select the
/// interface language.
///
/// The palette lives in `src/theme.rs` so its contrast is testable; this is only
/// the transfer. Language selection is idempotent — Slint re-reads the catalogue
/// on each call, and re-selecting the same language is a no-op — so calling it on
/// every presentation is cheaper than tracking the last value.
fn apply_appearance(window: &AppWindow, presentation: &UiPresentation) {
    let dark = presentation.appearance.dark;
    let palette = token_monitor_lite::theme::Palette::for_dark(dark);
    let theme = window.global::<Theme>();
    let colour = |value: token_monitor_lite::theme::Rgb| {
        slint::Color::from_rgb_u8(value.r, value.g, value.b)
    };
    theme.set_background(colour(palette.background));
    theme.set_surface(colour(palette.surface));
    theme.set_surface_alt(colour(palette.surface_alt));
    theme.set_text(colour(palette.text));
    theme.set_text_muted(colour(palette.text_muted));
    theme.set_text_faint(colour(palette.text_faint));
    theme.set_border(colour(palette.border));
    theme.set_accent(colour(palette.accent));
    theme.set_warning(colour(palette.warning));
    theme.set_danger(colour(palette.danger));
    theme.set_success(colour(palette.success));

    let (row_height, row_gap) = presentation.appearance.density.metrics();
    // Plain integers: the generated setter takes an `int` and the Slint side adds
    // the unit. Spacing visibly changes, which is what the setting promises.
    theme.set_row_height(row_height);
    theme.set_row_gap(row_gap);
    theme.set_reduced_motion(presentation.appearance.reduced_motion);

    // English is the source language, so selecting it (or failing to find a
    // catalogue) leaves the built-in strings in place rather than blanking them.
    let language = presentation.appearance.language;
    if language != token_monitor_lite::settings::Language::En {
        let _ = slint::select_bundled_translation(language.catalogue());
    } else {
        let _ = slint::select_bundled_translation("en");
    }
}

/// Apply the committed window policy: stacking, size and the render gate.
///
/// This is the only place `winit`/Slint window calls are driven from the policy,
/// so a change to "what the window should do" stays in [`token_monitor_lite::window`]
/// and this function only executes it.
/// The XDG config home for a Linux autostart entry, or a neutral path elsewhere.
fn config_home_for_autostart() -> PathBuf {
    if let Some(value) = std::env::var_os("XDG_CONFIG_HOME")
        && PathBuf::from(&value).is_absolute()
    {
        return PathBuf::from(value);
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".config")
}

/// Ask the OS to set or clear autostart, returning whether it actually took.
fn apply_autostart(config_home: &std::path::Path, enabled: bool) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let autostart = token_monitor_lite::autostart::for_current_platform(config_home);
    autostart.set_enabled(&exe, enabled).unwrap_or(false)
}

fn apply_window_policy(
    window: &AppWindow,
    controller: &Arc<Mutex<UiController>>,
    visibility: &std::cell::Cell<RenderState>,
) {
    let (behavior, scale, hidden, tray_mode) = match controller.lock() {
        Ok(controller) => {
            let presentation = controller.presentation();
            (
                presentation.window.behavior,
                presentation.window.scale,
                presentation.window.hidden_by_user,
                presentation.window.tray_mode,
            )
        }
        Err(_) => return,
    };

    // Stacking: floating is always-on-top; desktop is a lower level the platform
    // layer would apply if it supported one, so here it is simply not-on-top.
    let stacking = Stacking::from_behavior(behavior);
    window.set_window_always_on_top(stacking.always_on_top());

    // Size: the scale multiplies the logical size. A zero dimension keeps Slint's
    // own preferred size rather than producing a degenerate window.
    if let Some((width, height)) = scaled_size(1180, 760, scale) {
        window
            .window()
            .set_size(slint::PhysicalSize::new(width, height));
    }

    // Visibility + render gate. A hidden window is hidden, and the delivery pass
    // stops; a visible one resumes it, repainting at once so the window is not
    // showing a stale frame from before it was hidden.
    let was_visible = visibility.get() == RenderState::Visible;
    let state = render_state(hidden, true, tray::tray_capable());
    visibility.set(state);
    match state {
        RenderState::Hidden => {
            let _ = window.hide();
        }
        RenderState::Visible => {
            if !window.window().is_visible() {
                let _ = window.show();
            }
            // Showing again repaints now. While hidden the publish counter kept
            // advancing, so the delivery pass would otherwise suppress the first
            // frame — up to a second of stale pixels.
            if !was_visible {
                let presentation = presentation(controller);
                apply_presentation(window, presentation);
            }
        }
    }
    let _ = tray_mode;
}

fn apply_presentation(window: &AppWindow, presentation: UiPresentation) {
    apply_appearance(window, &presentation);
    window.set_tracked_tokens(presentation.home.tracked_tokens.into());
    window.set_input_tokens(presentation.home.input.into());
    window.set_output_tokens(presentation.home.output.into());
    window.set_cache_tokens(presentation.home.cache.into());
    window.set_reasoning_tokens(presentation.home.reasoning.into());
    window.set_cost(presentation.home.cost.into());
    window.set_empty_message(presentation.home.empty_message.into());
    window.set_source_headline(presentation.home.source_headline.into());
    window.set_period_heading(presentation.home.period_heading.into());
    window.set_period_index(presentation.home.period_index);
    window.set_has_usage(presentation.home.has_usage);
    window.set_input_permille(presentation.home.input_permille);
    window.set_output_permille(presentation.home.output_permille);
    window.set_cache_permille(presentation.home.cache_permille);
    window.set_reasoning_permille(presentation.home.reasoning_permille);
    window.set_page_label(presentation.page_label.into());
    window.set_trends_headline(presentation.trends.headline.into());
    window.set_trends(trend_model(presentation.trends.rows));
    window.set_trend_months(month_model(presentation.trends.months));
    window.set_trend_heatmap(heatmap_model(presentation.trends.heatmap));
    window.set_heatmap_note(presentation.trends.heatmap_note.into());
    window.set_models_headline(presentation.models.headline.into());
    window.set_models(model_model(presentation.models.rows));
    let detail = presentation.detail;
    window.set_detail_visible(detail.is_some());
    if let Some(detail) = detail {
        window.set_detail_heading(detail.heading.into());
        window.set_detail_model(detail.selected_model.into());
        window.set_detail_tracked(detail.tracked.into());
        window.set_detail_input(detail.input.into());
        window.set_detail_output(detail.output.into());
        window.set_detail_cache(detail.cache.into());
        window.set_detail_reasoning(detail.reasoning.into());
        window.set_detail_first_seen(detail.first_seen.into());
        window.set_detail_last_seen(detail.last_seen.into());
        window.set_detail_models(model_model(detail.models));
    } else {
        window.set_detail_heading("".into());
        window.set_detail_model("".into());
        window.set_detail_tracked("".into());
        window.set_detail_input("".into());
        window.set_detail_output("".into());
        window.set_detail_cache("".into());
        window.set_detail_reasoning("".into());
        window.set_detail_first_seen("".into());
        window.set_detail_last_seen("".into());
        window.set_detail_models(model_model(Vec::new()));
    }
    window.set_selection_notice(presentation.selection_notice.unwrap_or_default().into());
    window.set_refresh_available(presentation.refresh_available);
    window.set_can_previous(presentation.can_previous);
    window.set_can_next(presentation.can_next);
    window.set_watch_status(presentation.watch_status.into());
    window.set_update_status(presentation.update.status.into());
    window.set_update_available(presentation.update.available);
    window.set_update_busy(presentation.update.busy);
    window.set_recent_sessions(session_model(presentation.recent_sessions));
    window.set_sessions(session_model(presentation.sessions));
    window.set_sources(source_model(presentation.sources));
    window.set_settings_committed_timezone(presentation.settings.committed_timezone.into());
    window.set_settings_timezone(presentation.settings.draft_timezone.into());
    window.set_settings_validation_notice(presentation.settings.validation_notice.into());
    window.set_settings_notice(presentation.settings.notice.into());
    window.set_credential_status(presentation.settings.credential_status.into());
    window.set_settings_save_enabled(presentation.settings.save_enabled);
    window.set_settings_cancel_enabled(presentation.settings.cancel_enabled);
    window.set_settings_clients(settings_client_model(presentation.settings.clients));
    window.set_settings_sources(settings_source_model(presentation.settings.sources));
    window.set_import_report(import_report_model(presentation.settings.import_rows));
    let quota = presentation.quota;
    window.set_quota_headline(quota.headline.into());
    window.set_quota_rows(quota_model(quota.rows));
    window.set_quota_notice(quota.notice.unwrap_or_default().into());
    window.set_settings_committed_close_to_tray(presentation.settings.committed_close_to_tray);
    window.set_settings_close_to_tray(presentation.settings.draft_close_to_tray);
    window.set_tray_capable(presentation.settings.tray_capable);
    window.set_export_folder(presentation.settings.export_folder.into());
    window.set_export_notice(presentation.settings.export_notice.into());
    window.set_export_enabled(presentation.settings.export_enabled);
    window.set_theme_options(choice_model(presentation.settings.theme_options));
    window.set_density_options(choice_model(presentation.settings.density_options));
    window.set_motion_options(choice_model(presentation.settings.motion_options));
    window.set_currency_options(choice_model(presentation.settings.currency_options));
    window.set_language_options(choice_model(presentation.settings.language_options));
    window.set_home_module_rows(home_module_model(presentation.settings.home_module_rows));
    window.set_currency_rate_mode_options(choice_model(
        presentation.settings.currency_rate_mode_options,
    ));
    window.set_currency_rate_summary(presentation.settings.currency_rate_summary.into());
    window.set_currency_rate_draft(presentation.settings.currency_rate_draft.into());
    window.set_unit_options(choice_model(presentation.settings.unit_options));
    window.set_unit_summary(presentation.settings.unit_summary.into());
    window.set_window_behavior_options(choice_model(presentation.settings.window_behavior_options));
    window.set_tray_mode(presentation.settings.tray_mode);
    window.set_tray_content_options(choice_model(presentation.settings.tray_content_options));
    window.set_background_opacity(presentation.settings.background_opacity);
    window.set_color_rows(color_model(presentation.settings.color_rows));
    window.set_alias_grouping_options(choice_model(presentation.settings.alias_grouping_options));
    window.set_alias_rows(alias_model(presentation.settings.alias_rows));
    window.set_custom_price_rows(custom_price_model(presentation.settings.custom_price_rows));
    window.set_limits_enabled(presentation.settings.limits_enabled);
    window.set_limits_refresh_mode_options(choice_model(
        presentation.settings.limits_refresh_mode_options,
    ));
    window.set_limits_refresh_seconds(
        i32::try_from(presentation.settings.limits_refresh_ms / 1_000).unwrap_or(300),
    );
    window.set_show_limit_used(presentation.settings.show_limit_used);
    window.set_mask_limit_emails(presentation.settings.mask_limit_emails);
    window.set_subscription_rows(subscription_model(presentation.settings.subscription_rows));
    window.set_start_at_login(presentation.settings.start_at_login);
    window.set_start_at_login_applied(presentation.settings.start_at_login_applied);
    window.set_window_shortcut(presentation.settings.window_shortcut.into());
    window.set_window_shortcut_notice(presentation.settings.window_shortcut_notice.into());
    window.set_appearance_summary(presentation.settings.appearance_summary.into());
    window.set_currency_summary(presentation.settings.currency_summary.into());
    window.set_language_summary(presentation.settings.language_summary.into());
    window.set_settings_warnings(presentation.settings.settings_warnings.into());
    window.set_limit_providers(limit_provider_model(presentation.settings.limit_providers));
    window.set_selected_limit_provider(presentation.settings.selected_limit_provider.into());
    window.set_limit_credential_fields(limit_credential_field_model(
        presentation.settings.limit_credential_fields,
    ));
    window.set_limit_setting_options(limit_setting_option_model(
        presentation.settings.limit_setting_options,
    ));
    window.set_volcengine_region_draft(presentation.settings.volcengine_region_draft.into());
    window.set_volcengine_agent_region_draft(
        presentation.settings.volcengine_agent_region_draft.into(),
    );
    window.set_limit_credential_notice(presentation.settings.limit_credential_notice.into());
    window.set_limit_credential_save_enabled(presentation.settings.limit_credential_save_enabled);
    window.set_limit_credential_clear_enabled(presentation.settings.limit_credential_clear_enabled);
}

/// Render the badge bitmap Slint hands to the platform tray backend.
fn badge_image(tokens: &str, cost: &str) -> slint::Image {
    let pixels = tray::badge_rgba(tokens, cost);
    slint::Image::from_rgba8(SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        &pixels,
        tray::BADGE_SIZE,
        tray::BADGE_SIZE,
    ))
}

/// Push today's labels to the tray, and only when they actually changed.
///
/// The caller is the existing 100 ms snapshot delivery, so the tray adds no
/// timer, no watcher and no work while nothing is happening.
fn sync_tray(
    tray: &TrayIcon,
    state: &RefCell<Option<(String, String, String)>>,
    presentation: &UiPresentation,
) {
    let next = (
        presentation.tray.tokens.clone(),
        presentation.tray.cost.clone(),
        presentation.tray.tooltip.clone(),
    );
    if state.borrow().as_ref() == Some(&next) {
        return;
    }
    tray.set_badge(badge_image(&next.0, &next.1));
    tray.set_hover_text(next.2.clone().into());
    tray.set_label_text(format!("{} · {}", next.0, next.1).into());
    *state.borrow_mut() = Some(next);
}

fn begin_update_check(
    weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<UiController>>,
    available: Arc<Mutex<Option<UpdateCheck>>>,
) {
    if let Ok(mut controller) = controller.lock() {
        controller.set_update_checking();
    }
    if let Some(window) = weak.upgrade() {
        apply_presentation(&window, presentation(&controller));
    }
    std::thread::spawn(move || {
        let result = update::check_for_update(
            update::CURRENT_VERSION,
            UpdatePlatform::current(),
            &update::HttpsTransport,
        );
        let weak_ui = weak.clone();
        let controller_ui = controller.clone();
        let available_ui = available.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Ok(mut controller) = controller_ui.lock() {
                match &result {
                    Ok(Some(check)) => controller.set_update_available(&check.version),
                    Ok(None) => controller.set_update_current(update::CURRENT_VERSION),
                    Err(_) => controller.set_update_unavailable(),
                }
            }
            if let Ok(mut slot) = available_ui.lock() {
                *slot = result.ok().flatten();
            }
            if let Some(window) = weak_ui.upgrade() {
                apply_presentation(&window, presentation(&controller_ui));
            }
        });
    });
}

fn begin_update_install(
    weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<UiController>>,
    available: Arc<Mutex<Option<UpdateCheck>>>,
    root: Option<PathBuf>,
) {
    let Some(check) = available.lock().ok().and_then(|slot| slot.clone()) else {
        return;
    };
    if let Ok(mut controller) = controller.lock() {
        controller.set_update_downloading();
    }
    if let Some(window) = weak.upgrade() {
        apply_presentation(&window, presentation(&controller));
    }
    std::thread::spawn(move || {
        let root = root.unwrap_or_else(|| std::env::temp_dir().join("token-monitor-lite-updates"));
        let result =
            update::download_update(&check, &root, &update::HttpsTransport).and_then(|path| {
                update::install_update(&path, UpdatePlatform::current())
                    .map(|outcome| (path, outcome))
            });
        let quit = matches!(&result, Ok((_, InstallOutcome::Launched)));
        let weak_ui = weak.clone();
        let controller_ui = controller.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Ok(mut controller) = controller_ui.lock() {
                match &result {
                    Ok((path, InstallOutcome::Manual(_))) => {
                        controller.set_update_manual(&path.to_string_lossy());
                    }
                    Ok((_, InstallOutcome::Launched)) => controller.set_update_installing(),
                    Err(_) => controller.set_update_install_failed(),
                }
            }
            if let Some(window) = weak_ui.upgrade() {
                apply_presentation(&window, presentation(&controller_ui));
            }
            if quit {
                let _ = slint::quit_event_loop();
            }
        });
    });
}

fn session_model(rows: Vec<SessionRow>) -> ModelRc<SessionRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| SessionRowData {
                selection_key: row.selection_key.into(),
                client: row.identity.client.into(),
                session: row.identity.session.into(),
                title: row.title.into(),
                project: row.project.into(),
                group: row.group.into(),
                model: row.identity.model.into(),
                last_activity: row.last_activity.into(),
                input: row.input.into(),
                output: row.output.into(),
                cache: row.cache.into(),
                reasoning: row.reasoning.into(),
                tracked_tokens: row.tracked_tokens.into(),
                cost: row.cost.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn trend_model(rows: Vec<TrendRow>) -> ModelRc<TrendRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| TrendRowData {
                label: row.label.into(),
                total: row.total.into(),
                permille: row.permille,
            })
            .collect::<Vec<_>>(),
    ))
}

fn limit_provider_model(
    rows: Vec<token_monitor_lite::ui::LimitCredentialProviderRow>,
) -> ModelRc<LimitProviderRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| LimitProviderRowData {
                id: row.id.into(),
                label: row.label.into(),
                configured: row.configured,
                selected: row.selected,
            })
            .collect::<Vec<_>>(),
    ))
}

fn limit_credential_field_model(
    rows: Vec<token_monitor_lite::ui::LimitCredentialFieldRow>,
) -> ModelRc<LimitCredentialFieldData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| LimitCredentialFieldData {
                logical_id: row.logical_id.into(),
                label: row.label.into(),
                placeholder: row.placeholder.into(),
                secret: row.secret,
                configured: row.configured,
                value: row.draft_value.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn limit_setting_option_model(
    rows: Vec<token_monitor_lite::ui::LimitSettingOptionRow>,
) -> ModelRc<LimitSettingOptionData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| LimitSettingOptionData {
                key: row.key.into(),
                label: row.label.into(),
                value: row.value.into(),
                selected: row.selected,
            })
            .collect::<Vec<_>>(),
    ))
}

fn home_module_model(rows: Vec<HomeModuleRow>) -> ModelRc<HomeModuleRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| HomeModuleRowData {
                id: row.id.into(),
                label: row.label.into(),
                visible: row.visible,
                position: i32::try_from(row.position).unwrap_or(0),
            })
            .collect::<Vec<_>>(),
    ))
}

fn color_model(rows: Vec<ColorRow>) -> ModelRc<ColorRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| ColorRowData {
                key: row.key.into(),
                label: row.label.into(),
                value: row.value.into(),
                overridden: row.overridden,
            })
            .collect::<Vec<_>>(),
    ))
}

fn alias_model(rows: Vec<AliasRow>) -> ModelRc<AliasRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| AliasRowData {
                alias: row.alias.into(),
                canonical: row.canonical.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn custom_price_model(rows: Vec<CustomPriceRow>) -> ModelRc<CustomPriceRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| CustomPriceRowData {
                model: row.model.into(),
                input: row.input.into(),
                output: row.output.into(),
                cache_read: row.cache_read.into(),
                cache_write: row.cache_write.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn subscription_model(rows: Vec<SubscriptionRow>) -> ModelRc<SubscriptionRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| SubscriptionRowData {
                id: row.id.into(),
                provider: row.provider.into(),
                kind: row.kind.into(),
                plan: row.plan.into(),
                amount: row.amount.into(),
                cadence: row.cadence.into(),
                renews: row.renews.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn choice_model(rows: Vec<ChoiceRow>) -> ModelRc<ChoiceRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| ChoiceRowData {
                value: row.value.into(),
                label: row.label.into(),
                selected: row.selected,
            })
            .collect::<Vec<_>>(),
    ))
}

fn month_model(rows: Vec<MonthRow>) -> ModelRc<MonthRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| MonthRowData {
                month: row.month.into(),
                total: row.total.into(),
                permille: row.permille,
                partial: row.partial,
            })
            .collect::<Vec<_>>(),
    ))
}

fn heatmap_model(rows: Vec<HeatmapRow>) -> ModelRc<HeatmapRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| HeatmapRowData {
                weekday: row.weekday.into(),
                cells: ModelRc::new(VecModel::from(
                    row.cells
                        .into_iter()
                        .map(|cell| HeatmapCellData {
                            level: match cell.level {
                                HeatCell::Unknown => 0,
                                HeatCell::Empty => 1,
                                HeatCell::Level1 => 2,
                                HeatCell::Level2 => 3,
                                HeatCell::Level3 => 4,
                                HeatCell::Level4 => 5,
                            },
                            tooltip: cell.tooltip.into(),
                        })
                        .collect::<Vec<_>>(),
                )),
            })
            .collect::<Vec<_>>(),
    ))
}

fn model_model(rows: Vec<ModelRow>) -> ModelRc<ModelRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| ModelRowData {
                label: row.label.into(),
                total: row.total.into(),
                cost: row.cost.into(),
                permille: row.permille,
            })
            .collect::<Vec<_>>(),
    ))
}

fn quota_model(rows: Vec<token_monitor_lite::ui::QuotaRow>) -> ModelRc<QuotaRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| QuotaRowData {
                provider: row.provider.into(),
                heading: row.heading.into(),
                windows: ModelRc::new(VecModel::from(
                    row.windows
                        .into_iter()
                        .map(|window| QuotaWindowData {
                            label: window.label.into(),
                            used_percent: window.used_percent,
                            amount: window.amount.into(),
                            reset: window.reset.into(),
                            show_meter: window.show_meter,
                        })
                        .collect::<Vec<_>>(),
                )),
                status: row.status.into(),
                stale: row.stale,
                attention: row.attention,
            })
            .collect::<Vec<_>>(),
    ))
}

fn source_model(rows: Vec<SourceHealthRow>) -> ModelRc<SourceHealthRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| SourceHealthRowData {
                name: row.name.into(),
                format: row.format.into(),
                status: row.status.into(),
                detail: row.detail.into(),
                severity: severity_value(row.severity),
            })
            .collect::<Vec<_>>(),
    ))
}

fn settings_client_model(rows: Vec<SettingsClientRow>) -> ModelRc<SettingsClientRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| SettingsClientRowData {
                id: row.id.into(),
                label: row.label.into(),
                enabled: row.enabled,
                committed: row.committed,
            })
            .collect::<Vec<_>>(),
    ))
}

fn settings_source_model(rows: Vec<SettingsSourceRow>) -> ModelRc<SettingsSourceRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| SettingsSourceRowData {
                id: row.id.into(),
                name: row.name.into(),
                client: row.client.into(),
                selected: row.selected,
                committed: row.committed,
                status: row.status.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn import_report_model(rows: Vec<ImportReportRow>) -> ModelRc<ImportReportRowData> {
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|row| ImportReportRowData {
                artifact: row.artifact.into(),
                preservation: row.preservation.into(),
                semantic_import: row.semantic_import.into(),
                activation: row.activation.into(),
                records: row.records.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

fn severity_value(severity: SourceSeverity) -> i32 {
    match severity {
        SourceSeverity::Healthy => 0,
        SourceSeverity::Waiting => 1,
        SourceSeverity::Retained => 2,
        SourceSeverity::WatcherUnavailable => 3,
        SourceSeverity::Failed => 4,
    }
}
