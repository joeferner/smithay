//! wlr foreign toplevel management
//!
//! This protocol lets taskbars and docks list the open toplevels and ask the compositor to
//! activate, minimize, maximize, fullscreen or close them.
//!
//! Clients that can use it control every window, so consider limiting it to trusted clients with
//! [`WlrForeignToplevelManagerState::new_with_filter`]. To only list toplevels, see
//! [`foreign_toplevel_list`](super::foreign_toplevel_list).
//!
//! The compositor creates a [`WlrForeignToplevelHandle`] for every toplevel, and calls its `set_*`
//! functions when something changes, followed by [`WlrForeignToplevelHandle::send_done`]. All of
//! them only send events for actual changes, so they may also be called periodically with the
//! current state of the toplevel.
//!
//! ```no_run
//! use smithay::wayland::wlr_foreign_toplevel::{
//!     WlrForeignToplevelHandle, WlrForeignToplevelHandler, WlrForeignToplevelManagerState,
//! };
//! use wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_handle_v1::State as ToplevelState;
//! use wayland_server::protocol::{wl_output::WlOutput, wl_seat::WlSeat};
//!
//! pub struct State {
//!     wlr_foreign_toplevel: WlrForeignToplevelManagerState,
//! }
//!
//! smithay::delegate_dispatch2!(State);
//!
//! impl WlrForeignToplevelHandler for State {
//!     fn wlr_foreign_toplevel_state(&mut self) -> &mut WlrForeignToplevelManagerState {
//!         &mut self.wlr_foreign_toplevel
//!     }
//!
//!     fn activate(&mut self, toplevel: WlrForeignToplevelHandle, seat: WlSeat) {}
//!     fn close(&mut self, toplevel: WlrForeignToplevelHandle) {}
//!     fn set_maximized(&mut self, toplevel: WlrForeignToplevelHandle, maximized: bool) {}
//!     fn set_minimized(&mut self, toplevel: WlrForeignToplevelHandle, minimized: bool) {}
//!     fn set_fullscreen(&mut self, toplevel: WlrForeignToplevelHandle, output: Option<WlOutput>) {}
//!     fn unset_fullscreen(&mut self, toplevel: WlrForeignToplevelHandle) {}
//! }
//!
//! # let mut display = wayland_server::Display::<State>::new().unwrap();
//! # let display_handle = display.handle();
//! let mut state = State {
//!     wlr_foreign_toplevel: WlrForeignToplevelManagerState::new::<State>(&display_handle),
//! };
//!
//! let handle = state.wlr_foreign_toplevel.new_toplevel::<State>("Window Title", "com.example");
//! handle.set_states([ToplevelState::Activated]);
//! handle.send_done();
//!
//! // The window has been closed. The handle is inert from now on.
//! state.wlr_foreign_toplevel.remove_toplevel(&handle);
//! ```

use std::sync::{Arc, Mutex};

use wayland_protocols_wlr::foreign_toplevel::v1::server::{
    zwlr_foreign_toplevel_handle_v1::{self, State as ToplevelState, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
    backend::{ClientId, GlobalId},
    protocol::{wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface},
};

use crate::{
    output::Output,
    utils::{Logical, Rectangle, user_data::UserDataMap},
    wayland::{Dispatch2, GlobalData, GlobalDispatch2},
};

const VERSION: u32 = 3;

/// Handler for the wlr foreign toplevel management protocol
///
/// None of the requests have to be honored. If they are, the compositor reports the changed state
/// through the [`WlrForeignToplevelHandle`]. Requests for closed toplevels are not forwarded.
pub trait WlrForeignToplevelHandler: 'static {
    /// [`WlrForeignToplevelManagerState`] getter
    fn wlr_foreign_toplevel_state(&mut self) -> &mut WlrForeignToplevelManagerState;

    /// A client asks to activate the toplevel on the given seat
    fn activate(&mut self, toplevel: WlrForeignToplevelHandle, seat: WlSeat);

    /// A client asks to close the toplevel
    fn close(&mut self, toplevel: WlrForeignToplevelHandle);

    /// A client asks to maximize or unmaximize the toplevel
    fn set_maximized(&mut self, toplevel: WlrForeignToplevelHandle, maximized: bool);

    /// A client asks to minimize or unminimize the toplevel
    fn set_minimized(&mut self, toplevel: WlrForeignToplevelHandle, minimized: bool);

    /// A client asks to make the toplevel fullscreen, preferably on the given output
    fn set_fullscreen(&mut self, toplevel: WlrForeignToplevelHandle, output: Option<WlOutput>);

    /// A client asks to make the toplevel leave fullscreen
    fn unset_fullscreen(&mut self, toplevel: WlrForeignToplevelHandle);

    /// A client tells where on one of its surfaces it represents the toplevel, e.g. for minimize
    /// animations. `None` if it no longer does.
    fn set_rectangle(
        &mut self,
        toplevel: WlrForeignToplevelHandle,
        surface: WlSurface,
        rectangle: Option<Rectangle<i32, Logical>>,
    ) {
        let _ = (toplevel, surface, rectangle);
    }
}

/// One client object representing the toplevel
#[derive(Debug)]
struct Instance {
    // Each ZwlrForeignToplevelHandleV1 contains the handle in its user data, so this ref has to
    // be weak
    resource: Weak<ZwlrForeignToplevelHandleV1>,
    manager: Weak<ZwlrForeignToplevelManagerV1>,
    /// The outputs the client has been told about
    outputs: Vec<Weak<WlOutput>>,
    /// Events have been sent since the last `done`
    dirty: bool,
}

impl Instance {
    fn send(&mut self, event: impl FnOnce(&ZwlrForeignToplevelHandleV1)) {
        if let Ok(resource) = self.resource.upgrade() {
            event(&resource);
            self.dirty = true;
        }
    }

    fn send_outputs(&mut self, outputs: &[Output]) {
        let Some(client) = self.resource.upgrade().ok().and_then(|r| r.client()) else {
            return;
        };
        let current = outputs
            .iter()
            .flat_map(|output| output.client_outputs(&client))
            .collect::<Vec<_>>();
        let known = std::mem::take(&mut self.outputs)
            .into_iter()
            .filter_map(|output| output.upgrade().ok())
            .collect::<Vec<_>>();

        for output in known.iter().filter(|output| !current.contains(output)) {
            self.send(|resource| resource.output_leave(output));
        }
        for output in current.iter().filter(|output| !known.contains(output)) {
            self.send(|resource| resource.output_enter(output));
        }
        self.outputs = current.iter().map(Resource::downgrade).collect();
    }

    fn send_states(&mut self, states: &[ToplevelState]) {
        self.send(|resource| {
            let version = resource.version();
            let states = states
                .iter()
                .filter(|state| **state != ToplevelState::Fullscreen || version >= 2)
                .flat_map(|state| (*state as u32).to_ne_bytes())
                .collect();
            resource.state(states);
        });
    }

    fn send_parent(&mut self, parent: Option<&WlrForeignToplevelHandle>) {
        // Only an object from the same manager is meaningful to the client
        let parent = parent.and_then(|parent| parent.resource_for_manager(&self.manager));
        self.send(|resource| {
            if resource.version() >= zwlr_foreign_toplevel_handle_v1::EVT_PARENT_SINCE {
                resource.parent(parent.as_ref());
            }
        });
    }

    fn send_done(&mut self) {
        if std::mem::take(&mut self.dirty)
            && let Ok(resource) = self.resource.upgrade()
        {
            resource.done();
        }
    }
}

#[derive(Debug)]
struct Inner {
    title: String,
    app_id: String,
    states: Vec<ToplevelState>,
    parent: Option<WlrForeignToplevelWeakHandle>,
    outputs: Vec<Output>,
    instances: Vec<Instance>,
    closed: bool,
}

impl Inner {
    fn send_closed(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        // drain to prevent any events from being sent to closed handles
        for instance in self.instances.drain(..) {
            if let Ok(resource) = instance.resource.upgrade() {
                resource.closed();
            }
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.send_closed()
    }
}

/// Weak version of [`WlrForeignToplevelHandle`]
#[derive(Debug, Clone)]
pub struct WlrForeignToplevelWeakHandle {
    inner: std::sync::Weak<(Mutex<Inner>, UserDataMap)>,
}

impl WlrForeignToplevelWeakHandle {
    /// Upgrade to a strong [`WlrForeignToplevelHandle`]
    pub fn upgrade(&self) -> Option<WlrForeignToplevelHandle> {
        Some(WlrForeignToplevelHandle {
            inner: self.inner.upgrade()?,
        })
    }
}

/// Handle of a toplevel, used to tell clients about its state
///
/// Changes have to be followed by [`Self::send_done`].
#[derive(Debug, Clone)]
pub struct WlrForeignToplevelHandle {
    inner: Arc<(Mutex<Inner>, UserDataMap)>,
}

impl PartialEq for WlrForeignToplevelHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for WlrForeignToplevelHandle {}

impl WlrForeignToplevelHandle {
    fn new(title: String, app_id: String) -> Self {
        let inner = Inner {
            title,
            app_id,
            states: Vec::new(),
            parent: None,
            outputs: Vec::new(),
            instances: Vec::new(),
            closed: false,
        };
        Self {
            inner: Arc::new((Mutex::new(inner), UserDataMap::new())),
        }
    }

    /// Downgrade to a [`WlrForeignToplevelWeakHandle`]
    pub fn downgrade(&self) -> WlrForeignToplevelWeakHandle {
        WlrForeignToplevelWeakHandle {
            inner: Arc::downgrade(&self.inner),
        }
    }

    /// Attempt to retrieve the handle from an existing resource
    pub fn from_resource(resource: &ZwlrForeignToplevelHandleV1) -> Option<Self> {
        resource.data::<Self>().cloned()
    }

    /// Access the [`UserDataMap`] associated with this handle
    pub fn user_data(&self) -> &UserDataMap {
        &self.inner.1
    }

    /// Set the title of the toplevel
    pub fn set_title(&self, title: &str) {
        let mut inner = self.inner.0.lock().unwrap();
        if inner.title != title {
            inner.title = title.to_owned();
            for instance in &mut inner.instances {
                instance.send(|resource| resource.title(title.to_owned()));
            }
        }
    }

    /// Set the app_id of the toplevel
    pub fn set_app_id(&self, app_id: &str) {
        let mut inner = self.inner.0.lock().unwrap();
        if inner.app_id != app_id {
            inner.app_id = app_id.to_owned();
            for instance in &mut inner.instances {
                instance.send(|resource| resource.app_id(app_id.to_owned()));
            }
        }
    }

    /// Set the states of the toplevel, replacing all earlier ones
    pub fn set_states(&self, states: impl IntoIterator<Item = ToplevelState>) {
        let mut states = states.into_iter().collect::<Vec<_>>();
        states.sort_unstable_by_key(|state| *state as u32);
        states.dedup();

        let mut inner = self.inner.0.lock().unwrap();
        if inner.states != states {
            for instance in &mut inner.instances {
                instance.send_states(&states);
            }
            inner.states = states;
        }
    }

    /// Set the parent of the toplevel
    pub fn set_parent(&self, parent: Option<&WlrForeignToplevelHandle>) {
        // Its own parent would be a deadlock below, and is meaningless
        let parent = parent.filter(|parent| *parent != self);

        let mut inner = self.inner.0.lock().unwrap();
        let current = inner.parent.as_ref().and_then(|parent| parent.upgrade());
        if current.as_ref() != parent {
            inner.parent = parent.map(Self::downgrade);
            for instance in &mut inner.instances {
                instance.send_parent(parent);
            }
        }
    }

    /// Set the outputs the toplevel is visible on, replacing all earlier ones
    ///
    /// Clients may bind outputs at any time. Call this again (e.g. before flushing the clients) to
    /// also tell them about outputs they have bound since.
    pub fn set_outputs(&self, outputs: impl IntoIterator<Item = Output>) {
        let outputs = outputs.into_iter().collect::<Vec<_>>();
        let mut inner = self.inner.0.lock().unwrap();
        for instance in &mut inner.instances {
            instance.send_outputs(&outputs);
        }
        inner.outputs = outputs;
    }

    /// Tell clients that they have received all changes
    ///
    /// Does nothing for clients that haven't been sent any changes since the last time.
    pub fn send_done(&self) {
        for instance in &mut self.inner.0.lock().unwrap().instances {
            instance.send_done();
        }
    }

    /// The toplevel has been closed, the handle is inert from now on
    pub fn send_closed(&self) {
        self.inner.0.lock().unwrap().send_closed();
    }

    /// The title of the toplevel
    pub fn title(&self) -> String {
        self.inner.0.lock().unwrap().title.clone()
    }

    /// The app_id of the toplevel
    pub fn app_id(&self) -> String {
        self.inner.0.lock().unwrap().app_id.clone()
    }

    /// Whether the toplevel has been closed
    pub fn is_closed(&self) -> bool {
        self.inner.0.lock().unwrap().closed
    }

    fn resource_for_manager(
        &self,
        manager: &Weak<ZwlrForeignToplevelManagerV1>,
    ) -> Option<ZwlrForeignToplevelHandleV1> {
        let inner = self.inner.0.lock().unwrap();
        let instance = inner.instances.iter().find(|i| i.manager == *manager)?;
        instance.resource.upgrade().ok()
    }

    /// Create an object for the toplevel, without telling the client anything about it yet
    fn create_instance<D>(&self, dh: &DisplayHandle, client: &Client, manager: &ZwlrForeignToplevelManagerV1)
    where
        D: Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandle> + 'static,
    {
        let Ok(resource) =
            client.create_resource::<ZwlrForeignToplevelHandleV1, _, D>(dh, manager.version(), self.clone())
        else {
            return;
        };
        manager.toplevel(&resource);
        self.inner.0.lock().unwrap().instances.push(Instance {
            resource: resource.downgrade(),
            manager: manager.downgrade(),
            outputs: Vec::new(),
            dirty: false,
        });
    }

    /// Send everything there is to know to the object just created for `manager`
    fn init_instance(&self, manager: &ZwlrForeignToplevelManagerV1) {
        let mut inner = self.inner.0.lock().unwrap();
        let Inner {
            title,
            app_id,
            states,
            parent,
            outputs,
            instances,
            ..
        } = &mut *inner;
        let Some(instance) = instances.iter_mut().find(|i| i.manager == *manager) else {
            return;
        };
        instance.send(|resource| {
            resource.title(title.clone());
            resource.app_id(app_id.clone());
        });
        instance.send_outputs(outputs);
        instance.send_states(states);
        if let Some(parent) = parent.as_ref().and_then(|parent| parent.upgrade()) {
            instance.send_parent(Some(&parent));
        }
        instance.send_done();
    }

    fn remove_instance(&self, resource: &ZwlrForeignToplevelHandleV1) {
        let mut inner = self.inner.0.lock().unwrap();
        inner.instances.retain(|i| i.resource != *resource);
    }
}

/// State of the [`ZwlrForeignToplevelManagerV1`] global
#[derive(Debug)]
pub struct WlrForeignToplevelManagerState {
    global: GlobalId,
    toplevels: Vec<WlrForeignToplevelWeakHandle>,
    managers: Vec<ZwlrForeignToplevelManagerV1>,
    dh: DisplayHandle,
}

impl WlrForeignToplevelManagerState {
    /// Register new [`ZwlrForeignToplevelManagerV1`] global
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: WlrForeignToplevelHandler
            + GlobalDispatch<ZwlrForeignToplevelManagerV1, WlrForeignToplevelGlobalData>,
    {
        Self::new_with_filter::<D>(dh, |_| true)
    }

    /// Register new [`ZwlrForeignToplevelManagerV1`] global, only visible to some clients
    pub fn new_with_filter<D>(
        dh: &DisplayHandle,
        can_view: impl Fn(&Client) -> bool + Send + Sync + 'static,
    ) -> Self
    where
        D: WlrForeignToplevelHandler
            + GlobalDispatch<ZwlrForeignToplevelManagerV1, WlrForeignToplevelGlobalData>,
    {
        let global = dh.create_global::<D, ZwlrForeignToplevelManagerV1, _>(
            VERSION,
            WlrForeignToplevelGlobalData {
                filter: Box::new(can_view),
            },
        );
        Self {
            global,
            toplevels: Vec::new(),
            managers: Vec::new(),
            dh: dh.clone(),
        }
    }

    /// [`ZwlrForeignToplevelManagerV1`] GlobalId getter
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    /// Announce a new toplevel to the clients
    ///
    /// The toplevel counts as closed once the returned handle and all its clones are dropped.
    pub fn new_toplevel<D>(
        &mut self,
        title: impl Into<String>,
        app_id: impl Into<String>,
    ) -> WlrForeignToplevelHandle
    where
        D: WlrForeignToplevelHandler + Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandle>,
    {
        let handle = WlrForeignToplevelHandle::new(title.into(), app_id.into());
        for manager in &self.managers {
            if let Ok(client) = self.dh.get_client(manager.id()) {
                handle.create_instance::<D>(&self.dh, &client, manager);
                handle.init_instance(manager);
            }
        }
        self.toplevels.push(handle.downgrade());
        handle
    }

    /// Remove the toplevel, and tell the clients that it has been closed
    pub fn remove_toplevel(&mut self, handle: &WlrForeignToplevelHandle) {
        handle.send_closed();
        self.toplevels
            .retain(|h| h.upgrade().is_some_and(|h| h != *handle));
    }
}

/// Global data of [`ZwlrForeignToplevelManagerV1`]
pub struct WlrForeignToplevelGlobalData {
    filter: Box<dyn Fn(&Client) -> bool + Send + Sync>,
}

impl std::fmt::Debug for WlrForeignToplevelGlobalData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WlrForeignToplevelGlobalData")
            .finish_non_exhaustive()
    }
}

impl<D> GlobalDispatch2<ZwlrForeignToplevelManagerV1, D> for WlrForeignToplevelGlobalData
where
    D: WlrForeignToplevelHandler
        + Dispatch<ZwlrForeignToplevelManagerV1, GlobalData>
        + Dispatch<ZwlrForeignToplevelHandleV1, WlrForeignToplevelHandle>,
{
    fn bind(
        &self,
        state: &mut D,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, GlobalData);
        let state = state.wlr_foreign_toplevel_state();

        state.toplevels.retain(|handle| handle.upgrade().is_some());
        let toplevels = state
            .toplevels
            .iter()
            .filter_map(|handle| handle.upgrade())
            .filter(|handle| !handle.is_closed())
            .collect::<Vec<_>>();

        // All objects have to exist before any of them can be named as a parent
        for toplevel in &toplevels {
            toplevel.create_instance::<D>(dh, client, &manager);
        }
        for toplevel in &toplevels {
            toplevel.init_instance(&manager);
        }
        state.managers.push(manager);
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl<D> Dispatch2<ZwlrForeignToplevelManagerV1, D> for GlobalData
where
    D: WlrForeignToplevelHandler,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        manager: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_foreign_toplevel_manager_v1::Request::Stop => {
                state
                    .wlr_foreign_toplevel_state()
                    .managers
                    .retain(|m| m != manager);
                manager.finished();
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, manager: &ZwlrForeignToplevelManagerV1) {
        state
            .wlr_foreign_toplevel_state()
            .managers
            .retain(|m| m != manager);
    }
}

impl<D> Dispatch2<ZwlrForeignToplevelHandleV1, D> for WlrForeignToplevelHandle
where
    D: WlrForeignToplevelHandler,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Request;

        if let Request::SetRectangle { width, height, .. } = &request
            && (*width < 0 || *height < 0)
        {
            resource.post_error(
                zwlr_foreign_toplevel_handle_v1::Error::InvalidRectangle,
                "negative size",
            );
            return;
        }
        // Closed toplevels ignore everything but `destroy`, which needs no handling
        if self.is_closed() {
            return;
        }

        let toplevel = self.clone();
        match request {
            Request::SetMaximized => state.set_maximized(toplevel, true),
            Request::UnsetMaximized => state.set_maximized(toplevel, false),
            Request::SetMinimized => state.set_minimized(toplevel, true),
            Request::UnsetMinimized => state.set_minimized(toplevel, false),
            Request::Activate { seat } => state.activate(toplevel, seat),
            Request::Close => state.close(toplevel),
            Request::SetRectangle {
                surface,
                x,
                y,
                width,
                height,
            } => {
                let rectangle =
                    (width > 0 || height > 0).then(|| Rectangle::new((x, y).into(), (width, height).into()));
                state.set_rectangle(toplevel, surface, rectangle);
            }
            Request::SetFullscreen { output } => state.set_fullscreen(toplevel, output),
            Request::UnsetFullscreen => state.unset_fullscreen(toplevel),
            Request::Destroy => {}
            _ => unreachable!(),
        }
    }

    fn destroyed(&self, _state: &mut D, _client: ClientId, resource: &ZwlrForeignToplevelHandleV1) {
        self.remove_instance(resource);
    }
}
