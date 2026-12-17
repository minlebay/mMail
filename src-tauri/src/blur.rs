//! Настоящее размытие того, что под окном, силами KWin (протокол `org_kde_kwin_blur`),
//! и скрытие окна из панели задач (`org_kde_plasma_surface`) для режима «только трей».
//! GTK этих протоколов не знает, поэтому подключаемся к Wayland-соединению GTK и просим KWin сами.
//!
//! Скрытое окно (hide) GTK показывает уже на новой wl_surface — всё заказываем заново при map.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::error::Error;
use std::ffi::c_void;
use std::rc::{Rc, Weak};
use tauri::Manager;

use gtk::gdk;
use gtk::glib::translate::ToGlibPtr;
use gtk::prelude::*;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur::OrgKdeKwinBlur;
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur_manager::OrgKdeKwinBlurManager;
use wayland_protocols_plasma::plasma_shell::client::org_kde_plasma_shell::OrgKdePlasmaShell;
use wayland_protocols_plasma::plasma_shell::client::org_kde_plasma_surface::OrgKdePlasmaSurface;

extern "C" {
    fn gdk_wayland_display_get_wl_display(display: *mut gdk::ffi::GdkDisplay) -> *mut c_void;
    fn gdk_wayland_window_get_wl_surface(window: *mut gdk::ffi::GdkWindow) -> *mut c_void;
}

/// Текущая wl_surface окна GTK (null, пока окно не показано).
fn wl_surface_of(w: &gtk::Window) -> *mut c_void {
    match w.window() {
        // SAFETY: только читаем указатель, GTK владеет поверхностью.
        Some(gdk_window) => unsafe { gdk_wayland_window_get_wl_surface(gdk_window.to_glib_none().0) },
        None => std::ptr::null_mut(),
    }
}

pub struct State;

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: <WlRegistry as Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: OrgKdeKwinBlurManager);
delegate_noop!(State: OrgKdeKwinBlur);
delegate_noop!(State: OrgKdePlasmaShell);
delegate_noop!(State: ignore OrgKdePlasmaSurface);

// Окна, у которых включено размытие: GTK живёт в главном потоке, поэтому thread_local.
thread_local! {
    static WINDOWS: RefCell<HashMap<String, Rc<Glass>>> = RefCell::new(HashMap::new());
    static ENABLED: Cell<bool> = const { Cell::new(true) };
    static WATCHED: RefCell<Vec<(Weak<Glass>, gtk::glib::WeakRef<gtk::Window>)>> = const { RefCell::new(Vec::new()) };
}

/// Обновляет все живые окна, включая GTK-меню. Вызывать в главном потоке.
pub fn set_enabled(enabled: bool) {
    if ENABLED.with(|value| value.replace(enabled)) == enabled { return; }
    let windows = WATCHED.with(|watched| {
        let mut watched = watched.borrow_mut();
        watched.retain(|(glass, window)| glass.strong_count() > 0 && window.upgrade().is_some());
        watched.iter().filter_map(|(glass, window)| Some((glass.upgrade()?, window.upgrade()?))).collect::<Vec<_>>()
    });
    for (glass, window) in windows {
        let (width, height) = window.size();
        glass.reshape(&window, width, height);
    }
}

/// Состояние окна, переживающее смену wl_surface.
struct Glass {
    /// Радиус в логических пикселях окна: CSS-радиус, умноженный на масштаб WebKit.
    corner_radius: Cell<i32>,
    skip_taskbar: Cell<bool>,
    /// `None`, пока окно скрыто.
    current: RefCell<Option<KwinBlur>>,
}

impl Glass {
    fn reshape(&self, w: &gtk::Window, width: i32, height: i32) {
        if !w.is_mapped() {
            return;
        }
        if self.current.borrow().is_none() {
            self.attach(w);
            return;
        }
        // GTK мог тихо заменить wl_surface (например, окно, которому сразу меняют размер, —
        // окно настроек): размытие, заказанное для старой поверхности, тогда не действует.
        let stale = self.current.borrow().as_ref().is_some_and(|blur| blur.surface_ptr != wl_surface_of(w));
        if stale {
            eprintln!("mMail: у окна новая wl_surface — заново включаю размытие");
            self.current.borrow_mut().take();
            self.attach(w);
            return;
        }
        let radius = if w.is_maximized() { 0 } else { self.corner_radius.get() };
        if let Some(blur) = self.current.borrow().as_ref() {
            blur.set_shape(width, height, radius);
        }
    }

    fn attach(&self, w: &gtk::Window) {
        match KwinBlur::attach(w) {
            Ok(blur) => {
                blur.set_skip_taskbar(self.skip_taskbar.get());
                *self.current.borrow_mut() = Some(blur);
                let (width, height) = w.size();
                self.reshape(w, width, height);
            }
            Err(e) => eprintln!("mMail: размытие KWin недоступно: {e}"),
        }
    }
}

struct KwinBlur {
    conn: Connection,
    qh: QueueHandle<State>,
    compositor: WlCompositor,
    manager: OrgKdeKwinBlurManager,
    surface: WlSurface,
    blur: RefCell<Option<OrgKdeKwinBlur>>,
    shape: Cell<(i32, i32, i32)>,
    /// Указатель на wl_surface GTK, для которой заказано размытие.
    surface_ptr: *mut c_void,
    /// Есть не у всех композиторов; KWin даёт его и обычным приложениям.
    plasma_shell: Option<OrgKdePlasmaShell>,
    plasma_surface: RefCell<Option<OrgKdePlasmaSurface>>,
    gdk_window: gdk::Window,
    _queue: EventQueue<State>,
}

/// Включает размытие под окном и держит его форму в актуальном состоянии при ресайзе.
/// `corner_radius` — радиус скругления окна в UI; у развёрнутого окна углы прямые.
pub fn enable(window: &tauri::WebviewWindow, corner_radius: i32) -> Result<(), Box<dyn Error>> {
    set_enabled(window.app_handle().state::<crate::config::ConfigStore>().get().blur_enabled.unwrap_or(true));
    let gtk_window: gtk::Window = window.gtk_window()?.upcast();
    let glass = watch(&gtk_window, corner_radius);
    WINDOWS.with(|windows| windows.borrow_mut().insert(window.label().to_string(), glass));
    Ok(())
}

/// Размытие под всплывающим GTK-окном (родное контекстное меню): поверхность у него своя.
pub fn enable_popup(window: &gtk::Window, corner_radius: i32) {
    watch(window, corner_radius);
}

/// Меняет радиус скругления окна (например, при смене масштаба WebKit) и сразу
/// пересчитывает регион размытия. Вызывать в главном потоке.
pub fn set_corner_radius(window: &tauri::WebviewWindow, corner_radius: i32) {
    WINDOWS.with(|windows| {
        if let Some(glass) = windows.borrow().get(window.label()) {
            if glass.corner_radius.replace(corner_radius) == corner_radius {
                return;
            }
            if let Ok(gtk_window) = window.gtk_window() {
                let gtk_window: gtk::Window = gtk_window.upcast();
                let (width, height) = gtk_window.size();
                glass.reshape(&gtk_window, width, height);
            }
        }
    });
}

/// Подписка на жизненный цикл окна: заказ размытия при показе, форма при каждом ресайзе.
fn watch(gtk_window: &gtk::Window, corner_radius: i32) -> Rc<Glass> {
    let glass = Rc::new(Glass { corner_radius: Cell::new(corner_radius), skip_taskbar: Cell::new(false), current: RefCell::new(None) });
    WATCHED.with(|watched| {
        let mut watched = watched.borrow_mut();
        watched.retain(|(_, window)| window.upgrade().is_some());
        watched.push((Rc::downgrade(&glass), gtk_window.downgrade()));
    });
    // configure-event приходит на каждое изменение размера, в логических пикселях.
    let g = glass.clone();
    gtk_window.connect_configure_event(move |w, event| {
        let (width, height) = event.size();
        g.reshape(w, width as i32, height as i32);
        false
    });
    // GTK может завершить создание поверхности уже после map/configure.
    // На первом кадре повторяем проверку; неизменный регион не отправляется повторно.
    let g = glass.clone();
    gtk_window.connect_draw(move |w, _| {
        let (width, height) = w.size();
        g.reshape(w, width, height);
        gtk::glib::Propagation::Proceed
    });
    // Старая поверхность уничтожена GTK: забываем её объекты, не отправляя по ним запросов.
    let g = glass.clone();
    gtk_window.connect_unmap(move |_| {
        g.current.borrow_mut().take();
    });
    let g = glass.clone();
    gtk_window.connect_map(move |w| {
        if g.current.borrow().is_none() {
            g.attach(w);
        }
    });
    // Подписываемся до первой попытки: у нового окна поверхность может ещё не существовать.
    let (width, height) = gtk_window.size();
    glass.reshape(gtk_window, width, height);
    glass
}

/// Прячет окно из панели задач (или возвращает). Вызывать в главном потоке.
pub fn set_skip_taskbar(window: &tauri::WebviewWindow, skip: bool) {
    // На X11 и других композиторах сработает подсказка GTK; на KWin Wayland — только plasma_surface.
    let _ = window.set_skip_taskbar(skip);
    WINDOWS.with(|windows| {
        if let Some(glass) = windows.borrow().get(window.label()) {
            glass.skip_taskbar.set(skip);
            if let Some(blur) = glass.current.borrow().as_ref() {
                blur.set_skip_taskbar(skip);
            }
        }
    });
}

impl KwinBlur {
    fn attach(gtk_window: &gtk::Window) -> Result<Self, Box<dyn Error>> {
        let gdk_window = gtk_window.window().ok_or("окно ещё не создано")?;
        let display = gdk_window.display();
        if display.type_().name() != "GdkWaylandDisplay" {
            return Err("сессия не Wayland".into());
        }

        // SAFETY: дисплей и поверхность принадлежат GTK и живут, пока живёт окно (и процесс).
        let (display_ptr, surface_ptr) = unsafe {
            (
                gdk_wayland_display_get_wl_display(display.to_glib_none().0),
                gdk_wayland_window_get_wl_surface(gdk_window.to_glib_none().0),
            )
        };
        if display_ptr.is_null() || surface_ptr.is_null() {
            return Err("поверхность Wayland ещё не создана".into());
        }
        let conn = Connection::from_backend(unsafe { Backend::from_foreign_display(display_ptr.cast()) });
        let surface_id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface_ptr.cast()) }?;
        let surface = WlSurface::from_id(&conn, surface_id)?;

        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let compositor: WlCompositor = globals.bind(&qh, 1..=4, ())?;
        let manager: OrgKdeKwinBlurManager = globals
            .bind(&qh, 1..=1, ())
            .map_err(|_| "KWin не предоставляет org_kde_kwin_blur_manager")?;
        let plasma_shell: Option<OrgKdePlasmaShell> = globals.bind(&qh, 2..=8, ()).ok();
        queue.roundtrip(&mut State)?;

        Ok(Self {
            conn,
            qh,
            compositor,
            manager,
            surface,
            blur: RefCell::new(None),
            shape: Cell::new((0, 0, 0)),
            surface_ptr,
            plasma_shell,
            plasma_surface: RefCell::new(None),
            gdk_window,
            _queue: queue,
        })
    }

    fn set_skip_taskbar(&self, skip: bool) {
        let Some(shell) = &self.plasma_shell else {
            if skip {
                eprintln!("mMail: композитор не даёт org_kde_plasma_shell — окно останется в панели задач");
            }
            return;
        };
        let mut surface = self.plasma_surface.borrow_mut();
        // Роль plasma_surface у wl_surface может быть только одна — создаём один раз.
        let surface = surface.get_or_insert_with(|| shell.get_surface(&self.surface, &self.qh, ()));
        surface.set_skip_taskbar(u32::from(skip));
        let _ = self.conn.flush();
    }

    /// Размываем прямоугольник окна со скруглёнными углами (логические пиксели).
    /// KWin читает регион только при создании blur-объекта, поэтому на каждое изменение
    /// создаём новый и освобождаем старый — так же делает KWindowEffects в KDE.
    fn set_shape(&self, width: i32, height: i32, radius: i32) {
        if !ENABLED.with(Cell::get) {
            if let Some(blur) = self.blur.borrow_mut().take() {
                self.manager.unset(&self.surface);
                blur.release();
                self.shape.set((0, 0, 0));
                self.surface.commit();
                let _ = self.conn.flush();
                self.gdk_window.invalidate_rect(None, true);
            }
            return;
        }
        if self.shape.replace((width, height, radius)) == (width, height, radius) {
            return;
        }
        let region = self.compositor.create_region(&self.qh, ());
        region.add(0, radius, width, height - 2 * radius);
        for y in 0..radius {
            let dy = f64::from(radius - y) - 0.5;
            let inset = radius - (f64::from(radius * radius) - dy * dy).sqrt().floor() as i32;
            region.add(inset, y, width - 2 * inset, 1);
            region.add(inset, height - 1 - y, width - 2 * inset, 1);
        }
        let blur = self.manager.create(&self.surface, &self.qh, ());
        blur.set_region(Some(&region));
        blur.commit();
        region.destroy();
        if let Some(old) = self.blur.replace(Some(blur)) {
            old.release();
        }
        // Состояние размытия применяется на commit поверхности. Статичное окно (настройки) само
        // кадры не фиксирует, и размытие так и не включалось — фиксируем сами, как KWindowEffects.
        self.surface.commit();
        let _ = self.conn.flush();
        self.gdk_window.invalidate_rect(None, true);
    }
}
