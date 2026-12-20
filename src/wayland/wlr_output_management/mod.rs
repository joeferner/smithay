//! wlr output management
//!
//! This protocol lets clients such as `wlr-randr`, `kanshi` or a settings application list the
//! monitors ("heads") with their modes, and change their mode, position, transform, scale and
//! whether they are enabled, all at once.
//!
//! Heads are not [`Output`](crate::output::Output)s: a disabled monitor usually has no output,
//! but is still a head. The compositor describes every head with a [`Head`], identified by its
//! unique name (e.g. the connector name `DP-1`), and calls [`OutputManagementState::set_heads`]
//! with all of them whenever anything changes. Only the differences are sent to clients.
//!
//! When a client applies or tests a configuration,
//! [`OutputManagementHandler::apply_configuration`] is called with the requested state of every
//! head. Configurations made for an older set of heads are cancelled without asking the
//! compositor.
//!
//! Clients that can use it can turn off every monitor, so consider limiting it to trusted
//! clients with [`OutputManagementState::new_with_filter`].
//!
//! ```no_run
//! use smithay::wayland::wlr_output_management::{
//!     Head, HeadConfiguration, Mode, OutputManagementHandler, OutputManagementState,
//! };
//! use smithay::utils::Transform;
//!
//! pub struct State {
//!     output_management: OutputManagementState,
//! }
//!
//! smithay::delegate_dispatch2!(State);
//!
//! impl OutputManagementHandler for State {
//!     fn output_management_state(&mut self) -> &mut OutputManagementState {
//!         &mut self.output_management
//!     }
//!
//!     fn apply_configuration(&mut self, heads: Vec<HeadConfiguration>, test_only: bool) -> bool {
//!         // Check, and unless `test_only`, apply it; then call `set_heads` with the result.
//!         false
//!     }
//! }
//!
//! # let mut display = wayland_server::Display::<State>::new().unwrap();
//! # let display_handle = display.handle();
//! let mut state = State {
//!     output_management: OutputManagementState::new::<State>(&display_handle),
//! };
//!
//! let mode = Mode { size: (1920, 1080).into(), refresh: 60_000, preferred: true };
//! state.output_management.set_heads::<State>([Head {
//!     name: "DP-1".into(),
//!     description: "Example Monitor (DP-1)".into(),
//!     make: "Example".into(),
//!     model: "Monitor".into(),
//!     modes: vec![mode],
//!     current_mode: Some(mode),
//!     enabled: true,
//!     ..Head::default()
//! }]);
//! ```

use std::sync::Mutex;

use wayland_protocols_wlr::output_management::v1::server::{
    zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, AdaptiveSyncState, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
    backend::{ClientId, GlobalId},
};

use crate::{
    utils::{Logical, Physical, Point, Size, Transform},
    wayland::{Dispatch2, GlobalData, GlobalDispatch2},
};

const VERSION: u32 = 4;
/// `zwlr_output_mode_v1` only goes up to 3
const MODE_VERSION: u32 = 3;

/// Handler for the wlr output management protocol
pub trait OutputManagementHandler: 'static {
    /// [`OutputManagementState`] getter
    fn output_management_state(&mut self) -> &mut OutputManagementState;

    /// A client asks for this configuration: one entry for every head
    ///
    /// Returns whether it was (or, with `test_only`, would be) applied completely. Nothing may
    /// change when it returns false. After applying it, call
    /// [`OutputManagementState::set_heads`] with the new state.
    fn apply_configuration(&mut self, heads: Vec<HeadConfiguration>, test_only: bool) -> bool;
}

/// A mode of a head
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    /// Size in physical pixels
    pub size: Size<i32, Physical>,
    /// Refresh rate in mHz, 0 if unknown
    pub refresh: i32,
    /// Whether it's the head's preferred mode
    pub preferred: bool,
}

/// What the compositor tells clients about a head
#[derive(Debug, Clone, PartialEq)]
pub struct Head {
    /// Unique name, e.g. the connector name `DP-1`. Identifies the head.
    pub name: String,
    /// Human readable description
    pub description: String,
    /// Physical size in millimeters, (0, 0) if unknown
    pub physical_size: Size<i32, Logical>,
    /// Manufacturer, empty if unknown
    pub make: String,
    /// Model, empty if unknown
    pub model: String,
    /// Serial number, empty if unknown
    pub serial_number: String,
    /// The modes it supports
    pub modes: Vec<Mode>,
    /// Whether it's in use
    pub enabled: bool,
    /// The mode in use, if enabled. One of `modes`, or a custom one.
    pub current_mode: Option<Mode>,
    /// Position in the global compositor space, if enabled
    pub position: Point<i32, Logical>,
    /// Transform, if enabled
    pub transform: Transform,
    /// Scale, if enabled
    pub scale: f64,
    /// Whether adaptive sync is on, or `None` to not tell clients
    pub adaptive_sync: Option<bool>,
}

impl Default for Head {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            physical_size: (0, 0).into(),
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
            modes: Vec::new(),
            enabled: false,
            current_mode: None,
            position: (0, 0).into(),
            transform: Transform::Normal,
            scale: 1.0,
            adaptive_sync: None,
        }
    }
}

/// The mode a client asks for
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ModeChoice {
    /// One of the head's modes
    Mode(Mode),
    /// A mode it didn't advertise. The refresh rate is in mHz, 0 for any.
    Custom {
        /// Size in physical pixels
        size: Size<i32, Physical>,
        /// Refresh rate in mHz, 0 if the client doesn't care
        refresh: i32,
    },
}

/// The state a client asks for a head to be in
///
/// Settings the client left out are `None`: they should stay as they are.
#[derive(Debug, Clone, PartialEq)]
pub enum HeadConfiguration {
    /// The head should be in use
    Enabled {
        /// The head's name
        name: String,
        /// Its mode
        mode: Option<ModeChoice>,
        /// Its position in the global compositor space
        position: Option<Point<i32, Logical>>,
        /// Its transform
        transform: Option<Transform>,
        /// Its scale, always positive
        scale: Option<f64>,
        /// Whether adaptive sync should be on
        adaptive_sync: Option<bool>,
    },
    /// The head should not be in use
    Disabled {
        /// The head's name
        name: String,
    },
}

impl HeadConfiguration {
    /// The head's name
    pub fn name(&self) -> &str {
        match self {
            Self::Enabled { name, .. } | Self::Disabled { name } => name,
        }
    }
}

/// One client object representing a head
#[derive(Debug)]
struct HeadInstance {
    manager: ZwlrOutputManagerV1,
    head: ZwlrOutputHeadV1,
    modes: Vec<(Mode, ZwlrOutputModeV1)>,
}

impl HeadInstance {
    fn mode(&self, mode: &Mode) -> Option<&ZwlrOutputModeV1> {
        self.modes.iter().find(|(m, _)| m == mode).map(|(_, r)| r)
    }
}

/// User data of a `zwlr_output_head_v1`
#[derive(Debug)]
pub struct HeadData {
    /// None once the head is gone
    name: Mutex<Option<String>>,
}

/// User data of a `zwlr_output_mode_v1`
#[derive(Debug)]
pub struct ModeData {
    /// None once the mode is gone
    mode: Mutex<Option<Mode>>,
    head: Weak<ZwlrOutputHeadV1>,
}

/// User data of a `zwlr_output_configuration_v1`
#[derive(Debug)]
pub struct ConfigurationData {
    serial: u32,
    inner: Mutex<ConfigurationInner>,
}

#[derive(Debug, Default)]
struct ConfigurationInner {
    /// Heads enabled with their pending settings, and heads disabled (None)
    heads: Vec<(Weak<ZwlrOutputHeadV1>, Option<ZwlrOutputConfigurationHeadV1>)>,
    used: bool,
}

/// User data of a `zwlr_output_configuration_head_v1`
#[derive(Debug)]
pub struct ConfigurationHeadData {
    head: Weak<ZwlrOutputHeadV1>,
    pending: Mutex<Pending>,
}

#[derive(Debug, Default, Clone)]
struct Pending {
    mode: Option<ModeChoice>,
    position: Option<Point<i32, Logical>>,
    transform: Option<Transform>,
    scale: Option<f64>,
    adaptive_sync: Option<bool>,
}

/// State of the [`ZwlrOutputManagerV1`] global
#[derive(Debug)]
pub struct OutputManagementState {
    global: GlobalId,
    dh: DisplayHandle,
    heads: Vec<(Head, Vec<HeadInstance>)>,
    managers: Vec<ZwlrOutputManagerV1>,
    serial: u32,
}

impl OutputManagementState {
    /// Register new [`ZwlrOutputManagerV1`] global
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: OutputManagementHandler + GlobalDispatch<ZwlrOutputManagerV1, OutputManagementGlobalData>,
    {
        Self::new_with_filter::<D>(dh, |_| true)
    }

    /// Register new [`ZwlrOutputManagerV1`] global, only visible to some clients
    pub fn new_with_filter<D>(
        dh: &DisplayHandle,
        can_view: impl Fn(&Client) -> bool + Send + Sync + 'static,
    ) -> Self
    where
        D: OutputManagementHandler + GlobalDispatch<ZwlrOutputManagerV1, OutputManagementGlobalData>,
    {
        let global = dh.create_global::<D, ZwlrOutputManagerV1, _>(
            VERSION,
            OutputManagementGlobalData {
                filter: Box::new(can_view),
            },
        );
        Self {
            global,
            dh: dh.clone(),
            heads: Vec::new(),
            managers: Vec::new(),
            serial: 0,
        }
    }

    /// [`ZwlrOutputManagerV1`] GlobalId getter
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    /// The heads as last set
    pub fn heads(&self) -> impl Iterator<Item = &Head> {
        self.heads.iter().map(|(head, _)| head)
    }

    /// Tell clients about all heads, replacing the earlier ones
    ///
    /// Heads are matched by name. Only differences are sent; if there are any, the serial changes
    /// and configurations made before are cancelled.
    pub fn set_heads<D>(&mut self, heads: impl IntoIterator<Item = Head>)
    where
        D: OutputManagementHandler
            + Dispatch<ZwlrOutputHeadV1, HeadData>
            + Dispatch<ZwlrOutputModeV1, ModeData>,
    {
        let new = heads.into_iter().collect::<Vec<_>>();
        let mut changed = false;

        // Gone
        let (kept, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut self.heads)
            .into_iter()
            .partition(|(head, _)| new.iter().any(|h| h.name == head.name));
        for (_, instances) in gone {
            changed = true;
            for instance in instances {
                finish_head(&instance);
            }
        }
        self.heads = kept;

        for head in new {
            match self.heads.iter_mut().find(|(h, _)| h.name == head.name) {
                Some((old, instances)) => {
                    if *old != head {
                        changed = true;
                        for instance in instances.iter_mut() {
                            update_instance::<D>(&self.dh, instance, old, &head);
                        }
                        *old = head;
                    }
                }
                None => {
                    changed = true;
                    let mut instances = Vec::new();
                    for manager in &self.managers {
                        if let Some(instance) = announce::<D>(&self.dh, manager, &head) {
                            instances.push(instance);
                        }
                    }
                    self.heads.push((head, instances));
                }
            }
        }

        if changed {
            self.serial = self.serial.wrapping_add(1);
            for manager in &self.managers {
                manager.done(self.serial);
            }
        }
    }

    fn name_of(&self, head: &ZwlrOutputHeadV1) -> Option<String> {
        head.data::<HeadData>()?.name.lock().unwrap().clone()
    }

    fn remove_manager(&mut self, manager: &ZwlrOutputManagerV1) {
        self.managers.retain(|m| m != manager);
        for (_, instances) in &mut self.heads {
            instances.retain(|instance| instance.manager != *manager);
        }
    }
}

fn finish_head(instance: &HeadInstance) {
    for (_, mode) in &instance.modes {
        if let Some(data) = mode.data::<ModeData>() {
            *data.mode.lock().unwrap() = None;
        }
        mode.finished();
    }
    if let Some(data) = instance.head.data::<HeadData>() {
        *data.name.lock().unwrap() = None;
    }
    instance.head.finished();
}

fn new_mode<D>(dh: &DisplayHandle, head: &ZwlrOutputHeadV1, mode: &Mode) -> Option<ZwlrOutputModeV1>
where
    D: Dispatch<ZwlrOutputModeV1, ModeData> + 'static,
{
    let client = head.client()?;
    let resource = client
        .create_resource::<ZwlrOutputModeV1, _, D>(
            dh,
            head.version().min(MODE_VERSION),
            ModeData {
                mode: Mutex::new(Some(*mode)),
                head: head.downgrade(),
            },
        )
        .ok()?;
    head.mode(&resource);
    resource.size(mode.size.w, mode.size.h);
    if mode.refresh > 0 {
        resource.refresh(mode.refresh);
    }
    if mode.preferred {
        resource.preferred();
    }
    Some(resource)
}

/// The modes to announce: the head's, and a custom current one
fn all_modes(head: &Head) -> Vec<Mode> {
    let mut modes = head.modes.clone();
    if let Some(current) = head.current_mode
        && !modes.contains(&current)
    {
        modes.push(current);
    }
    modes
}

fn send_enabled_state(instance: &HeadInstance, head: &Head) {
    let resource = &instance.head;
    if let Some(mode) = head.current_mode.as_ref().and_then(|m| instance.mode(m)) {
        resource.current_mode(mode);
    }
    resource.position(head.position.x, head.position.y);
    resource.transform(head.transform.into());
    resource.scale(head.scale);
}

fn send_adaptive_sync(resource: &ZwlrOutputHeadV1, adaptive_sync: Option<bool>) {
    if let Some(on) = adaptive_sync
        && resource.version() >= zwlr_output_head_v1::EVT_ADAPTIVE_SYNC_SINCE
    {
        resource.adaptive_sync(if on {
            AdaptiveSyncState::Enabled
        } else {
            AdaptiveSyncState::Disabled
        });
    }
}

fn announce<D>(dh: &DisplayHandle, manager: &ZwlrOutputManagerV1, head: &Head) -> Option<HeadInstance>
where
    D: Dispatch<ZwlrOutputHeadV1, HeadData> + Dispatch<ZwlrOutputModeV1, ModeData> + 'static,
{
    let client = manager.client()?;
    let resource = client
        .create_resource::<ZwlrOutputHeadV1, _, D>(
            dh,
            manager.version(),
            HeadData {
                name: Mutex::new(Some(head.name.clone())),
            },
        )
        .ok()?;
    manager.head(&resource);
    resource.name(head.name.clone());
    resource.description(head.description.clone());
    if head.physical_size.w > 0 && head.physical_size.h > 0 {
        resource.physical_size(head.physical_size.w, head.physical_size.h);
    }
    let modes = all_modes(head)
        .iter()
        .filter_map(|mode| Some((*mode, new_mode::<D>(dh, &resource, mode)?)))
        .collect();
    let instance = HeadInstance {
        manager: manager.clone(),
        head: resource,
        modes,
    };
    let resource = &instance.head;
    resource.enabled(head.enabled as i32);
    if head.enabled {
        send_enabled_state(&instance, head);
    }
    if resource.version() >= zwlr_output_head_v1::EVT_MAKE_SINCE {
        if !head.make.is_empty() {
            resource.make(head.make.clone());
        }
        if !head.model.is_empty() {
            resource.model(head.model.clone());
        }
        if !head.serial_number.is_empty() {
            resource.serial_number(head.serial_number.clone());
        }
    }
    send_adaptive_sync(resource, head.adaptive_sync);
    Some(instance)
}

fn update_instance<D>(dh: &DisplayHandle, instance: &mut HeadInstance, old: &Head, new: &Head)
where
    D: Dispatch<ZwlrOutputModeV1, ModeData> + 'static,
{
    let resource = instance.head.clone();
    if old.description != new.description {
        resource.description(new.description.clone());
    }
    if old.physical_size != new.physical_size && new.physical_size.w > 0 && new.physical_size.h > 0 {
        resource.physical_size(new.physical_size.w, new.physical_size.h);
    }

    // Modes that went away, then new ones
    let wanted = all_modes(new);
    instance.modes.retain(|(mode, object)| {
        let keep = wanted.contains(mode);
        if !keep {
            if let Some(data) = object.data::<ModeData>() {
                *data.mode.lock().unwrap() = None;
            }
            object.finished();
        }
        keep
    });
    for mode in wanted {
        if instance.mode(&mode).is_none()
            && let Some(object) = new_mode::<D>(dh, &resource, &mode)
        {
            instance.modes.push((mode, object));
        }
    }

    if old.enabled != new.enabled {
        resource.enabled(new.enabled as i32);
    }
    if new.enabled {
        let fresh = !old.enabled;
        if fresh || old.current_mode != new.current_mode {
            if let Some(mode) = new.current_mode.as_ref().and_then(|m| instance.mode(m)) {
                resource.current_mode(mode);
            }
        }
        if fresh || old.position != new.position {
            resource.position(new.position.x, new.position.y);
        }
        if fresh || old.transform != new.transform {
            resource.transform(new.transform.into());
        }
        if fresh || old.scale != new.scale {
            resource.scale(new.scale);
        }
    }
    if resource.version() >= zwlr_output_head_v1::EVT_MAKE_SINCE {
        if old.make != new.make && !new.make.is_empty() {
            resource.make(new.make.clone());
        }
        if old.model != new.model && !new.model.is_empty() {
            resource.model(new.model.clone());
        }
        if old.serial_number != new.serial_number && !new.serial_number.is_empty() {
            resource.serial_number(new.serial_number.clone());
        }
    }
    if old.adaptive_sync != new.adaptive_sync {
        send_adaptive_sync(&resource, new.adaptive_sync);
    }
}

/// Global data of [`ZwlrOutputManagerV1`]
pub struct OutputManagementGlobalData {
    filter: Box<dyn Fn(&Client) -> bool + Send + Sync>,
}

impl std::fmt::Debug for OutputManagementGlobalData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputManagementGlobalData")
            .finish_non_exhaustive()
    }
}

impl<D> GlobalDispatch2<ZwlrOutputManagerV1, D> for OutputManagementGlobalData
where
    D: OutputManagementHandler
        + Dispatch<ZwlrOutputManagerV1, GlobalData>
        + Dispatch<ZwlrOutputHeadV1, HeadData>
        + Dispatch<ZwlrOutputModeV1, ModeData>,
{
    fn bind(
        &self,
        state: &mut D,
        dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrOutputManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, GlobalData);
        let state = state.output_management_state();
        for (head, instances) in &mut state.heads {
            if let Some(instance) = announce::<D>(dh, &manager, head) {
                instances.push(instance);
            }
        }
        manager.done(state.serial);
        state.managers.push(manager);
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl<D> Dispatch2<ZwlrOutputManagerV1, D> for GlobalData
where
    D: OutputManagementHandler + Dispatch<ZwlrOutputConfigurationV1, ConfigurationData>,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        manager: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_output_manager_v1::Request::CreateConfiguration { id, serial } => {
                data_init.init(
                    id,
                    ConfigurationData {
                        serial,
                        inner: Mutex::new(ConfigurationInner::default()),
                    },
                );
            }
            zwlr_output_manager_v1::Request::Stop => {
                state.output_management_state().remove_manager(manager);
                manager.finished();
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, manager: &ZwlrOutputManagerV1) {
        state.output_management_state().remove_manager(manager);
    }
}

impl<D> Dispatch2<ZwlrOutputHeadV1, D> for HeadData
where
    D: OutputManagementHandler,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &ZwlrOutputHeadV1,
        request: zwlr_output_head_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_output_head_v1::Request::Release => forget_head(state, resource),
            _ => unreachable!(),
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, resource: &ZwlrOutputHeadV1) {
        forget_head(state, resource);
    }
}

fn forget_head<D: OutputManagementHandler>(state: &mut D, resource: &ZwlrOutputHeadV1) {
    for (_, instances) in &mut state.output_management_state().heads {
        instances.retain(|instance| instance.head != *resource);
    }
}

impl<D> Dispatch2<ZwlrOutputModeV1, D> for ModeData
where
    D: OutputManagementHandler,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &ZwlrOutputModeV1,
        request: zwlr_output_mode_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_output_mode_v1::Request::Release => forget_mode(state, resource),
            _ => unreachable!(),
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, resource: &ZwlrOutputModeV1) {
        forget_mode(state, resource);
    }
}

fn forget_mode<D: OutputManagementHandler>(state: &mut D, resource: &ZwlrOutputModeV1) {
    for (_, instances) in &mut state.output_management_state().heads {
        for instance in instances {
            instance.modes.retain(|(_, mode)| mode != resource);
        }
    }
}

impl<D> Dispatch2<ZwlrOutputConfigurationV1, D> for ConfigurationData
where
    D: OutputManagementHandler + Dispatch<ZwlrOutputConfigurationHeadV1, ConfigurationHeadData>,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        use zwlr_output_configuration_v1::{Error, Request};

        let mut inner = self.inner.lock().unwrap();
        let configured =
            |inner: &ConfigurationInner, head: &ZwlrOutputHeadV1| inner.heads.iter().any(|(h, _)| h == head);
        match request {
            Request::EnableHead { id, head } => {
                let object = data_init.init(
                    id,
                    ConfigurationHeadData {
                        head: head.downgrade(),
                        pending: Mutex::new(Pending::default()),
                    },
                );
                if inner.used {
                    resource.post_error(Error::AlreadyUsed, "the configuration was used");
                } else if configured(&inner, &head) {
                    resource.post_error(Error::AlreadyConfiguredHead, "the head is configured already");
                } else {
                    inner.heads.push((head.downgrade(), Some(object)));
                }
            }
            Request::DisableHead { head } => {
                if inner.used {
                    resource.post_error(Error::AlreadyUsed, "the configuration was used");
                } else if configured(&inner, &head) {
                    resource.post_error(Error::AlreadyConfiguredHead, "the head is configured already");
                } else {
                    inner.heads.push((head.downgrade(), None));
                }
            }
            Request::Apply | Request::Test => {
                if std::mem::replace(&mut inner.used, true) {
                    resource.post_error(Error::AlreadyUsed, "the configuration was used");
                    return;
                }
                let test_only = matches!(request, Request::Test);
                let heads = std::mem::take(&mut inner.heads);
                drop(inner);
                match self.configuration(state, resource, heads) {
                    Ok(Some(heads)) => {
                        if state.apply_configuration(heads, test_only) {
                            resource.succeeded();
                        } else {
                            resource.failed();
                        }
                    }
                    Ok(None) => resource.cancelled(),
                    Err(()) => {}
                }
            }
            Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl ConfigurationData {
    /// What the client asked for, None if it's outdated, Err if it posted an error
    #[allow(clippy::type_complexity)]
    fn configuration<D: OutputManagementHandler>(
        &self,
        state: &mut D,
        resource: &ZwlrOutputConfigurationV1,
        heads: Vec<(Weak<ZwlrOutputHeadV1>, Option<ZwlrOutputConfigurationHeadV1>)>,
    ) -> Result<Option<Vec<HeadConfiguration>>, ()> {
        let state = state.output_management_state();
        if self.serial != state.serial {
            return Ok(None);
        }
        let mut configuration = Vec::new();
        for (head, settings) in heads {
            // A head that went away since: the serial changed
            let Some(name) = head.upgrade().ok().and_then(|h| state.name_of(&h)) else {
                return Ok(None);
            };
            configuration.push(match settings {
                None => HeadConfiguration::Disabled { name },
                Some(settings) => {
                    let pending = settings
                        .data::<ConfigurationHeadData>()
                        .map(|data| data.pending.lock().unwrap().clone())
                        .unwrap_or_default();
                    HeadConfiguration::Enabled {
                        name,
                        mode: pending.mode,
                        position: pending.position,
                        transform: pending.transform,
                        scale: pending.scale,
                        adaptive_sync: pending.adaptive_sync,
                    }
                }
            });
        }
        let missing = state
            .heads
            .iter()
            .any(|(head, _)| !configuration.iter().any(|c| c.name() == head.name));
        if missing {
            resource.post_error(
                zwlr_output_configuration_v1::Error::UnconfiguredHead,
                "every head has to be enabled or disabled",
            );
            return Err(());
        }
        Ok(Some(configuration))
    }
}

impl<D> Dispatch2<ZwlrOutputConfigurationHeadV1, D> for ConfigurationHeadData
where
    D: OutputManagementHandler,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        resource: &ZwlrOutputConfigurationHeadV1,
        request: zwlr_output_configuration_head_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use zwlr_output_configuration_head_v1::{Error, Request};

        let mut pending = self.pending.lock().unwrap();
        let already = |set: bool| {
            if set {
                resource.post_error(Error::AlreadySet, "this was set already");
            }
            set
        };
        match request {
            Request::SetMode { mode } => {
                if already(pending.mode.is_some()) {
                    return;
                }
                let data = mode.data::<ModeData>();
                let ours = data.is_some_and(|data| data.head == self.head);
                match data.and_then(|data| *data.mode.lock().unwrap()) {
                    // A mode that went away: the configuration will be cancelled
                    None if ours => {
                        pending.mode = Some(ModeChoice::Custom {
                            size: (0, 0).into(),
                            refresh: 0,
                        })
                    }
                    Some(found) if ours => pending.mode = Some(ModeChoice::Mode(found)),
                    _ => resource.post_error(Error::InvalidMode, "the mode isn't the head's"),
                }
            }
            Request::SetCustomMode {
                width,
                height,
                refresh,
            } => {
                if already(pending.mode.is_some()) {
                    return;
                }
                if width <= 0 || height <= 0 || refresh < 0 {
                    resource.post_error(Error::InvalidCustomMode, "invalid size or refresh rate");
                    return;
                }
                pending.mode = Some(ModeChoice::Custom {
                    size: (width, height).into(),
                    refresh,
                });
            }
            Request::SetPosition { x, y } => {
                if !already(pending.position.is_some()) {
                    pending.position = Some((x, y).into());
                }
            }
            Request::SetTransform { transform } => {
                if already(pending.transform.is_some()) {
                    return;
                }
                match transform {
                    WEnum::Value(transform) => pending.transform = Some(transform.into()),
                    WEnum::Unknown(_) => resource.post_error(Error::InvalidTransform, "unknown transform"),
                }
            }
            Request::SetScale { scale } => {
                if already(pending.scale.is_some()) {
                    return;
                }
                if scale.is_finite() && scale > 0.0 {
                    pending.scale = Some(scale);
                } else {
                    resource.post_error(Error::InvalidScale, "the scale has to be positive");
                }
            }
            Request::SetAdaptiveSync { state } => {
                if already(pending.adaptive_sync.is_some()) {
                    return;
                }
                match state {
                    WEnum::Value(AdaptiveSyncState::Enabled) => pending.adaptive_sync = Some(true),
                    WEnum::Value(AdaptiveSyncState::Disabled) => pending.adaptive_sync = Some(false),
                    _ => resource.post_error(Error::InvalidAdaptiveSyncState, "unknown state"),
                }
            }
            _ => unreachable!(),
        }
    }
}
