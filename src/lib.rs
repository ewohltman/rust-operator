use gateway_api::httproutes::{
    HttpRoute, HttpRouteParentRefs, HttpRouteRules, HttpRouteRulesBackendRefs,
    HttpRouteRulesMatches, HttpRouteRulesMatchesPath, HttpRouteRulesMatchesPathType, HttpRouteSpec,
};
use k8s_openapi::api::apps::v1::{Deployment, DeploymentSpec, DeploymentStatus};
use k8s_openapi::api::core::v1::{
    ConfigMap, ConfigMapVolumeSource, Container, ContainerPort, Namespace, NamespaceSpec, PodSpec,
    PodTemplateSpec, Service, ServicePort, ServiceSpec, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{
    Condition, LabelSelector, ObjectMeta, OwnerReference, Time,
};
use kube::api::entry;
use kube::runtime::events::Recorder;
use kube::runtime::reflector::{ObjectRef, Store};
use kube::{Client, CustomResource, KubeSchema};
use kube::{ResourceExt, config};
use schemars::json_schema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tracing_subscriber::EnvFilter;

/// A static web page served by nginx.
#[derive(
    CustomResource, Serialize, Deserialize, Default, Debug, PartialEq, Eq, Clone, KubeSchema,
)]
#[kube(
    group = "demo.ephemeral-roles.net",
    version = "v1alpha1",
    kind = "Webpage",
    namespaced,
    doc = "An HTML webpage.",
    status = "WebpageStatus",
    shortname = "wp",
    derive = "PartialEq",
    derive = "Default",
    // the name is the URL's first label and goes into the `wp-<name>` Namespace (63 characters)
    // and the `webpage-<name>` instance label (63 characters)
    validation = Rule::new("self.metadata.name.size() <= 55 && self.metadata.name.matches('^[a-z0-9]([-a-z0-9]*[a-z0-9])?$')")
        .message("name must be at most 55 lowercase letters, digits and '-', starting and ending with a letter or digit"),
    printcolumn(
        name = "Ready",
        type_ = "string",
        json_path = r#".status.conditions[?(@.type=="Ready")].status"#,
        description = "Whether the resource is ready",
    )
)]
#[x_kube(validation = "has(self.html) != has(self.htmlFrom)")]
#[serde(rename_all = "camelCase")]
pub struct WebpageSpec {
    /// An HTML document to serve as `index.html`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = MAX_HTML_BYTES))]
    #[kube(validation = Rule::new("self.lowerAscii().startsWith('<!doctype html>')").message("not a full HTML document"))]
    pub html: Option<String>,

    /// A `ConfigMap` with a data value for `index.html`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_from: Option<HtmlFrom>,

    /// How many nginx pods to run at the same time.
    #[serde(default = "default_replicas")]
    #[schemars(range(min = 0, max = 10))]
    pub replicas: i32,
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Eq, Clone, KubeSchema)]
#[serde(rename_all = "camelCase")]
pub struct HtmlFrom {
    /// The name of the `ConfigMap` with a data value for `index.html`.
    pub config_map_name: String,
}

fn default_replicas() -> i32 {
    1
}

/// Observed state of a `Webpage`, written only by the operator.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, KubeSchema)]
#[serde(rename_all = "camelCase")]
pub struct WebpageStatus {
    /// Ready pods, as reported by the Deployment.
    pub ready_replicas: i32,
    /// The `metadata.generation` this status was computed from.
    pub observed_generation: Option<i64>,
    /// Represents the latest available observations of a webpage's current state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(schema_with = "conditions")]
    pub conditions: Vec<Condition>,
}

fn conditions(_: &mut schemars::generate::SchemaGenerator) -> schemars::Schema {
    json_schema!({
        "type": "array",
        "x-kubernetes-list-type": "map",
        "x-kubernetes-list-map-keys": ["type"],
        "items": {
            "type": "object",
            "properties": {
                "lastTransitionTime": { "format": "date-time", "type": "string" },
                "message": { "type": "string" },
                "observedGeneration": { "type": "integer", "format": "int64", "default": 0 },
                "reason": { "type": "string" },
                "status": { "type": "string" },
                "type": { "type": "string" }
            },
            "required": [
                "lastTransitionTime",
                "message",
                "reason",
                "status",
                "type"
            ],
        },
    })
}

/// Defines a Result type for this module.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors returned by this module.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    TracingSetup(Box<dyn std::error::Error + Send + Sync>),

    #[error(transparent)]
    Read(#[from] config::KubeconfigError),

    #[error("current context not set")]
    CurrentContextNotSet,

    #[error("current context not kind: {0}")]
    CurrentContextNotKind(String),
}

pub const MANAGER: &str = "rust-operator";
pub const MAX_HTML_BYTES: usize = 1_000_000;
pub const NAME_LABEL: &str = "app.kubernetes.io/name";
pub const INSTANCE_LABEL: &str = "app.kubernetes.io/instance";
pub const MANAGED_BY_LABEL: &str = "app.kubernetes.io/managed-by";
pub const FINALIZER_NAME: &str = "demo.ephemeral-roles.net/finalizer";

pub type ReconcileResult<T, E = ReconcileError> = std::result::Result<T, E>;

/// Errors returned by this module.
#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    #[error(transparent)]
    PermanentError(#[from] PermanentError),

    #[error(transparent)]
    TransientError(#[from] TransientError),

    #[error("error adding finalizer")]
    AddFinalizer(#[source] kube::Error),

    #[error("error removing finalizer")]
    RemoveFinalizer(#[source] kube::Error),

    #[error("unnamed object error")]
    UnnamedObject,

    #[error("invalid finalizer error")]
    InvalidFinalizer,
}

#[derive(Debug, thiserror::Error)]
pub enum PermanentError {
    #[error("controller owner reference not set")]
    EmptyControllerOwnerReference,

    #[error("namespace not set")]
    EmptyNamespace,

    #[error("no html source provided")]
    NoHtmlSource,

    #[error(transparent)]
    Serde(#[from] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum TransientError {
    #[error("error getting namespace")]
    GetNamespace(#[source] kube::Error),

    #[error("error creating namespace")]
    CreateNamespace(#[source] kube::Error),

    #[error("error deleting namespace")]
    DeleteNamespace(#[source] kube::Error),

    #[error("error getting config map")]
    GetConfigMap(#[source] kube::Error),

    #[error("error committing config map")]
    CommitConfigMap(#[source] entry::CommitError),

    #[error("error getting deployment")]
    GetDeployment(#[source] kube::Error),

    #[error("error applying {kind} to {target}")]
    Patch {
        kind: String,
        target: String,
        #[source]
        source: Box<kube::Error>,
    },

    #[error("error applying {kind} status to {target}")]
    PatchStatus {
        kind: String,
        target: String,
        #[source]
        source: Box<kube::Error>,
    },
}

pub struct Context {
    pub recorder: Recorder,
    pub client: Client,
}

/// Sets global tracing subscriber with defaults.
///
/// # Errors
///
/// Returns an `Err` if the global tracing subscriber could not be set.
pub fn init_tracing_default(json: bool) -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if json {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .flatten_event(true)
            .try_init()
            .map_err(Error::TracingSetup)
    } else {
        tracing_subscriber::fmt()
            .compact()
            .with_env_filter(filter)
            .with_file(true)
            .with_line_number(true)
            .try_init()
            .map_err(Error::TracingSetup)
    }
}

#[must_use]
pub fn managed_by_label_selector() -> String {
    format!("{MANAGED_BY_LABEL}={MANAGER}")
}

/// Returns a Kube config if current context is set to a kind cluster.
///
/// # Errors
///
/// Returns an `Err` if the file cannot be read, current context is not set, or
/// if the current context does not start with 'kind-'.
pub fn kind_cluster_guard() -> Result<config::Kubeconfig> {
    let config = config::Kubeconfig::read()?;
    match &config.current_context {
        Some(ctx) => {
            if !ctx.starts_with("kind-") {
                return Err(Error::CurrentContextNotKind(ctx.clone()));
            }

            Ok(config)
        }
        None => Err(Error::CurrentContextNotSet),
    }
}

const WP_NAMESPACE_PREFIX: &str = "wp";

const PUBLIC_GATEWAY_LABEL: &str = "ephemeral-roles.net/public-gateway";

/// On a `wp-<name>` Namespace: the namespace of the Webpage `<name>` bound to its URL.
const BOUND_NAMESPACE_LABEL: &str = "demo.ephemeral-roles.net/bound-namespace";

/// The `wp-<name>` Namespace of the Webpage `namespace/name`. Its name is unique cluster-wide, so
/// whoever creates it binds `https://<name>.ephemeral-roles.net`.
#[must_use]
pub fn new_namespace(namespace: &str, name: &str) -> Namespace {
    let mut labels = new_match_labels(name);
    labels.insert(PUBLIC_GATEWAY_LABEL.to_string(), "true".to_string());
    labels.insert("linkerd.io/inject".to_string(), "enabled".to_string());
    labels.insert(BOUND_NAMESPACE_LABEL.to_string(), namespace.to_string());

    Namespace {
        metadata: ObjectMeta {
            name: Some(target_namespace(name)),
            labels: Some(labels),
            ..Default::default()
        },
        spec: Some(NamespaceSpec::default()),
        ..Default::default()
    }
}

/// Whether `wp` is the Webpage bound to the URL of `ns`, its `wp-<name>` Namespace. A Namespace
/// without the label is never adopted: one made before the label gets it by hand.
#[must_use]
pub fn is_bound_by(ns: &Namespace, wp: &Webpage) -> bool {
    wp.namespace()
        .is_some_and(|wp_ns| ns.labels().get(BOUND_NAMESPACE_LABEL) == Some(&wp_ns))
}

fn target_namespace(name: &str) -> String {
    format!("{WP_NAMESPACE_PREFIX}-{name}")
}

#[must_use]
pub fn new_object_meta(name: &str, controller_ref: &OwnerReference) -> ObjectMeta {
    ObjectMeta {
        name: Some(name.to_string()),
        labels: Some(new_match_labels(name)),
        owner_references: Some(vec![controller_ref.clone()]),
        ..Default::default()
    }
}

pub const INDEX_FILE: &str = "index.html";

#[must_use]
pub fn new_config_map(name: &str, controller_ref: &OwnerReference, html: &str) -> ConfigMap {
    ConfigMap {
        metadata: new_object_meta(name, controller_ref),
        data: Some(BTreeMap::from([(INDEX_FILE.to_string(), html.to_string())])),
        ..Default::default()
    }
}

const PORT_NAME: &str = "http";
const PORT_NUMBER: i32 = 80;
const DEFAULT_FILE_LOCATION: &str = "/usr/share/nginx/html";

#[must_use]
pub fn new_deployment(wp: &Webpage, name: &str, controller_ref: &OwnerReference) -> Deployment {
    Deployment {
        metadata: new_object_meta(name, controller_ref),
        spec: DeploymentSpec {
            replicas: Some(wp.spec.replicas),
            selector: LabelSelector {
                match_labels: Some(new_match_labels(name)),
                match_expressions: None,
            },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(new_match_labels(name).clone()),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    containers: vec![Container {
                        name: name.to_string(),
                        image: Some("nginx".to_string()),
                        ports: Some(vec![ContainerPort {
                            name: Some(PORT_NAME.to_string()),
                            container_port: PORT_NUMBER,
                            ..Default::default()
                        }]),
                        volume_mounts: Some(vec![VolumeMount {
                            name: name.to_string(),
                            mount_path: DEFAULT_FILE_LOCATION.to_string(),
                            read_only: Some(true),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }],
                    volumes: Some(vec![Volume {
                        name: name.to_string(),
                        config_map: Some(ConfigMapVolumeSource {
                            name: name.to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

#[must_use]
pub fn new_service(name: &str, controller_ref: &OwnerReference) -> Service {
    Service {
        metadata: new_object_meta(name, controller_ref),
        spec: Some(ServiceSpec {
            selector: Some(new_match_labels(name)),
            ports: Some(vec![ServicePort {
                name: Some(PORT_NAME.to_string()),
                port: PORT_NUMBER,
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[must_use]
pub fn new_http_route(name: &str, controller_ref: &OwnerReference) -> HttpRoute {
    let parent_ref = HttpRouteParentRefs {
        name: "public".to_string(),
        namespace: Some("envoy-gateway-system".to_string()),
        section_name: Some("https-wildcard".to_string()),
        ..Default::default()
    };

    let rule_match = HttpRouteRulesMatches {
        path: Some(HttpRouteRulesMatchesPath {
            r#type: Some(HttpRouteRulesMatchesPathType::PathPrefix),
            value: Some("/".to_string()),
        }),
        ..Default::default()
    };

    let backend_ref = HttpRouteRulesBackendRefs {
        kind: Some("Service".to_string()),
        name: name.to_string(),
        port: Some(PORT_NUMBER),
        ..Default::default()
    };

    let rules = HttpRouteRules {
        matches: Some(vec![rule_match]),
        backend_refs: Some(vec![backend_ref]),
        ..Default::default()
    };

    HttpRoute {
        metadata: new_object_meta(name, controller_ref),
        spec: HttpRouteSpec {
            hostnames: Some(vec![format!("{name}.ephemeral-roles.net")]),
            parent_refs: Some(vec![parent_ref]),
            rules: Some(vec![rules]),
        },
        ..Default::default()
    }
}

const CONDITION_STATUS_UNKNOWN: &str = "Unknown";
const CONDITION_STATUS_TRUE: &str = "True";
const CONDITION_STATUS_FALSE: &str = "False";
pub const CONDITION_REASON_HTML_TOO_LARGE: &str = "HtmlTooLarge";
pub const CONDITION_REASON_CONFIG_MAP_NOT_FOUND: &str = "ConfigMapNotFound";
pub const CONDITION_REASON_CONFIG_MAP_KEY_NOT_FOUND: &str = "ConfigMapKeyNotFound";
pub const CONDITION_REASON_URL_IN_USE: &str = "UrlInUse";
const CONDITION_REASON_WAITING: &str = "Waiting";
const CONDITION_REASON_PROGRESSING: &str = "Progressing";
const CONDITION_REASON_READY: &str = "Ready";
pub const CONDITION_TYPE: &str = "Ready";

#[must_use]
pub fn new_too_large_status(
    generation: Option<i64>,
    wp_status: &WebpageStatus,
    html: &str,
) -> WebpageStatus {
    WebpageStatus {
        ready_replicas: 0,
        observed_generation: generation,
        conditions: vec![new_condition(
            generation,
            ready_condition(wp_status),
            CONDITION_STATUS_FALSE.to_string(),
            CONDITION_REASON_HTML_TOO_LARGE.to_string(),
            format!("html is {} bytes, max {MAX_HTML_BYTES}", html.len()),
        )],
    }
}

#[must_use]
pub fn new_config_map_not_found_status(
    generation: Option<i64>,
    wp_status: &WebpageStatus,
) -> WebpageStatus {
    WebpageStatus {
        ready_replicas: 0,
        observed_generation: generation,
        conditions: vec![new_condition(
            generation,
            ready_condition(wp_status),
            CONDITION_STATUS_FALSE.to_string(),
            CONDITION_REASON_CONFIG_MAP_NOT_FOUND.to_string(),
            "waiting for config map".to_string(),
        )],
    }
}

#[must_use]
pub fn new_config_map_key_not_found_status(
    generation: Option<i64>,
    wp_status: &WebpageStatus,
) -> WebpageStatus {
    WebpageStatus {
        ready_replicas: 0,
        observed_generation: generation,
        conditions: vec![new_condition(
            generation,
            ready_condition(wp_status),
            CONDITION_STATUS_FALSE.to_string(),
            CONDITION_REASON_CONFIG_MAP_KEY_NOT_FOUND.to_string(),
            "waiting for config map key".to_string(),
        )],
    }
}

/// The status of a Webpage whose URL is bound to the Webpage of `ns`, its `wp-<name>` Namespace.
#[must_use]
pub fn new_url_in_use_status(
    wp: &Webpage,
    wp_status: &WebpageStatus,
    ns: &Namespace,
) -> WebpageStatus {
    let name = wp.name_any();
    let holder = ns.labels().get(BOUND_NAMESPACE_LABEL).map_or_else(
        || "another Webpage".to_string(),
        |ns| format!("Webpage {ns}/{name}"),
    );

    WebpageStatus {
        ready_replicas: 0,
        observed_generation: wp.metadata.generation,
        conditions: vec![new_condition(
            wp.metadata.generation,
            ready_condition(wp_status),
            CONDITION_STATUS_FALSE.to_string(),
            CONDITION_REASON_URL_IN_USE.to_string(),
            format!("https://{name}.ephemeral-roles.net is already bound to {holder}"),
        )],
    }
}

#[must_use]
pub fn new_status(
    wp: &Webpage,
    wp_status: &WebpageStatus,
    dep_status: &DeploymentStatus,
) -> WebpageStatus {
    let (status, reason) = match (
        dep_status.observed_generation,
        dep_status.ready_replicas.unwrap_or_default(),
    ) {
        (None, _) => (CONDITION_STATUS_UNKNOWN, CONDITION_REASON_WAITING),
        (_, r) if r == wp.spec.replicas => (CONDITION_STATUS_TRUE, CONDITION_REASON_READY),
        _ => (CONDITION_STATUS_FALSE, CONDITION_REASON_PROGRESSING),
    };

    WebpageStatus {
        ready_replicas: dep_status.ready_replicas.unwrap_or_default(),
        observed_generation: wp.metadata.generation,
        conditions: vec![new_condition(
            wp.metadata.generation,
            ready_condition(wp_status),
            status.to_string(),
            reason.to_string(),
            format!("https://{}.ephemeral-roles.net", wp.name_any()),
        )],
    }
}

/// Returns the `Ready` condition from a status, if it has one.
#[must_use]
pub fn ready_condition(wp_status: &WebpageStatus) -> Option<&Condition> {
    wp_status
        .conditions
        .iter()
        .find(|c| c.type_ == CONDITION_TYPE)
}

/// The Webpages named `<name>` for a `wp-<name>` Namespace (cluster-scoped, so it can't carry a
/// usable owner reference to a namespaced Webpage) or a child named `<name>` inside it: the one
/// bound to its URL and any waiting for that URL.
#[must_use]
pub fn created_by(store: &Store<Webpage>, object_meta: &ObjectMeta) -> Vec<ObjectRef<Webpage>> {
    map_to_object_ref(store, |wp| {
        let target_ns = target_namespace(&wp.name_any());
        match object_meta.namespace.as_deref() {
            None => object_meta.name.as_deref() == Some(target_ns.as_str()),
            Some(ns) => ns == target_ns && object_meta.name == Some(wp.name_any()),
        }
    })
}

/// The Webpages that `ConfigMap`s reference.
#[must_use]
pub fn references(store: &Store<Webpage>, cm: &ConfigMap) -> Vec<ObjectRef<Webpage>> {
    map_to_object_ref(store, |wp| {
        if ResourceExt::namespace(cm) != ResourceExt::namespace(wp) {
            return false;
        }

        if let Some(html_from) = &wp.spec.html_from {
            return cm.name_any() == html_from.config_map_name;
        }

        false
    })
}

fn map_to_object_ref<P>(store: &Store<Webpage>, predicate: P) -> Vec<ObjectRef<Webpage>>
where
    P: Fn(&Webpage) -> bool,
{
    store
        .state_filter(predicate)
        .into_iter()
        .map(|wp| ObjectRef::from(wp.as_ref()))
        .collect()
}

fn new_condition(
    observed_generation: Option<i64>,
    old: Option<&Condition>,
    status: String,
    reason: String,
    message: String,
) -> Condition {
    Condition {
        type_: CONDITION_TYPE.to_string(),
        // only move the timestamp when status flips
        last_transition_time: old.filter(|c| c.status == status).map_or_else(
            || Time(k8s_openapi::jiff::Timestamp::now()),
            |c| c.last_transition_time.clone(),
        ),
        observed_generation,
        status,
        reason,
        message,
    }
}

#[must_use]
fn new_match_labels(name: &str) -> BTreeMap<String, String> {
    let kind = <Webpage as kube::Resource>::kind(&());
    BTreeMap::from([
        (NAME_LABEL.to_string(), kind.to_ascii_lowercase()),
        (
            INSTANCE_LABEL.to_string(),
            format!("{}-{name}", kind.to_ascii_lowercase()),
        ),
        (MANAGED_BY_LABEL.to_string(), MANAGER.to_string()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use kube::{CustomResourceExt, Resource};

    const WP_NAME: &str = "test-name";
    const WP_NAMESPACE: &str = "test-namespace";
    const EXPECTED_NAMESPACE: &str = const_format::concatcp!(WP_NAMESPACE_PREFIX, "-", WP_NAME);
    const UID: &str = "test-uid";
    const EXPECTED_HTML: &str = "<!doctype html><html></html>";
    const EXPECTED_REPLICAS: i32 = 2;
    const GENERATION: i64 = 3;

    #[test]
    fn test_crd_spec_change() {
        let new = serde_json::to_value(Webpage::crd()).unwrap();
        let current: serde_json::Value =
            serde_json::from_reader(std::fs::File::open("manifests/crd.json").unwrap()).unwrap();

        pretty_assertions::assert_eq!(new, current, "crd changed. run `make crd` to regenerate.");
    }

    #[test]
    fn test_new_namespace() {
        let namespace = new_namespace(WP_NAMESPACE, WP_NAME);
        assert_eq!(namespace.metadata.name.unwrap(), EXPECTED_NAMESPACE);

        let labels = namespace.metadata.labels.unwrap();
        assert_eq!(*labels.get(PUBLIC_GATEWAY_LABEL).unwrap(), true.to_string());
        assert_eq!(labels.get(BOUND_NAMESPACE_LABEL).unwrap(), WP_NAMESPACE);

        assert!(namespace.spec.is_some());
    }

    #[test]
    fn test_new_object_meta() {
        let owner_ref = new_namespace_controller_ref();
        let om = new_object_meta(WP_NAME, &owner_ref);
        assert_eq!(om.name.unwrap(), WP_NAME);
        assert_eq!(om.labels.unwrap(), new_match_labels(WP_NAME));
        assert_eq!(om.owner_references.unwrap(), vec![owner_ref]);
    }

    #[test]
    fn test_new_config_map() {
        let wp = new_webpage();
        let owner_ref = new_namespace_controller_ref();
        let cm = new_config_map(WP_NAME, &owner_ref, &wp.spec.html.unwrap());
        assert_eq!(cm.data.unwrap().get(INDEX_FILE).unwrap(), EXPECTED_HTML);
    }

    #[test]
    fn test_new_deployment() {
        let wp = new_webpage();
        let owner_ref = new_namespace_controller_ref();
        let dep = new_deployment(&wp, WP_NAME, &owner_ref);
        assert_eq!(dep.spec.replicas.unwrap(), EXPECTED_REPLICAS);
    }

    #[test]
    fn test_new_service() {
        let wp = new_webpage();
        let owner_ref = new_namespace_controller_ref();

        let service = new_service(WP_NAME, &owner_ref);
        let spec = service.spec.unwrap();
        let selector = spec.selector.unwrap();

        let service_ports = spec.ports.unwrap();
        assert_eq!(service_ports.len(), 1);

        let service_port = service_ports.into_iter().next().unwrap();
        assert_eq!(service_port.name.unwrap(), PORT_NAME);
        assert_eq!(service_port.port, PORT_NUMBER);

        let dep = new_deployment(&wp, WP_NAME, &owner_ref);
        let pod_labels = dep.spec.template.metadata.unwrap().labels.unwrap();

        assert_eq!(selector, pod_labels);
    }

    #[test]
    fn test_new_http_route() {
        let owner_ref = new_namespace_controller_ref();

        let http_route = new_http_route(WP_NAME, &owner_ref);
        assert_eq!(http_route.metadata.name.unwrap(), WP_NAME);

        let spec = http_route.spec;
        assert_eq!(
            spec.hostnames.unwrap(),
            vec![format!("{WP_NAME}.ephemeral-roles.net")]
        );

        let parent_refs = spec.parent_refs.unwrap();
        assert_eq!(parent_refs.len(), 1);

        let parent_ref = parent_refs.into_iter().next().unwrap();
        assert_eq!(parent_ref.name, "public");
        assert_eq!(parent_ref.namespace.unwrap(), "envoy-gateway-system");
        assert_eq!(parent_ref.section_name.unwrap(), "https-wildcard");

        let rules = spec.rules.unwrap();
        assert_eq!(rules.len(), 1);

        let rule = rules.into_iter().next().unwrap();
        let path = rule
            .matches
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .path
            .unwrap();
        assert_eq!(
            path.r#type.unwrap(),
            HttpRouteRulesMatchesPathType::PathPrefix
        );
        assert_eq!(path.value.unwrap(), "/");

        let backend_refs = rule.backend_refs.unwrap();
        assert_eq!(backend_refs.len(), 1);

        let backend_ref = backend_refs.into_iter().next().unwrap();
        assert_eq!(backend_ref.kind.unwrap(), "Service");
        assert_eq!(backend_ref.name, WP_NAME);
        assert_eq!(backend_ref.port.unwrap(), PORT_NUMBER);
    }

    #[test]
    fn test_new_status() {
        let mut wp = new_webpage();
        wp.metadata.generation = Some(GENERATION);
        let cases = [
            (
                None,
                None,
                CONDITION_STATUS_UNKNOWN,
                CONDITION_REASON_WAITING,
            ),
            (
                Some(1),
                Some(EXPECTED_REPLICAS),
                CONDITION_STATUS_TRUE,
                CONDITION_REASON_READY,
            ),
            (
                Some(1),
                Some(1),
                CONDITION_STATUS_FALSE,
                CONDITION_REASON_PROGRESSING,
            ),
            (
                Some(1),
                None,
                CONDITION_STATUS_FALSE,
                CONDITION_REASON_PROGRESSING,
            ),
        ];
        for (observed_generation, ready_replicas, status, reason) in cases {
            let dep_status = new_deployment_status(observed_generation, ready_replicas);
            let wp_status = new_status(&wp, &WebpageStatus::default(), &dep_status);
            assert_eq!(wp_status.ready_replicas, ready_replicas.unwrap_or_default());
            assert_eq!(wp_status.observed_generation, Some(GENERATION));
            assert_eq!(wp_status.conditions.len(), 1);
            let condition = &wp_status.conditions[0];
            assert_eq!(condition.type_, CONDITION_TYPE);
            assert_eq!(condition.status, status);
            assert_eq!(condition.reason, reason);
            assert_eq!(condition.observed_generation, Some(GENERATION));
            assert_eq!(
                condition.message,
                format!("https://{WP_NAME}.ephemeral-roles.net")
            );
        }
    }

    #[test]
    fn test_new_too_large_status() {
        let status = new_too_large_status(Some(GENERATION), &WebpageStatus::default(), "");
        assert_eq!(status.conditions[0].status, CONDITION_STATUS_FALSE);
        assert_eq!(status.conditions[0].reason, CONDITION_REASON_HTML_TOO_LARGE);
    }

    #[test]
    fn test_new_config_map_not_found_status() {
        let status = new_config_map_not_found_status(Some(GENERATION), &WebpageStatus::default());
        assert_eq!(status.conditions[0].status, CONDITION_STATUS_FALSE);
        assert_eq!(
            status.conditions[0].reason,
            CONDITION_REASON_CONFIG_MAP_NOT_FOUND
        );
    }

    #[test]
    fn test_new_config_map_key_not_found_status() {
        let status =
            new_config_map_key_not_found_status(Some(GENERATION), &WebpageStatus::default());
        assert_eq!(status.conditions[0].status, CONDITION_STATUS_FALSE);
        assert_eq!(
            status.conditions[0].reason,
            CONDITION_REASON_CONFIG_MAP_KEY_NOT_FOUND
        );
    }

    #[test]
    fn test_new_condition() {
        let mut wp = new_webpage();
        wp.metadata.generation = Some(GENERATION);

        // the transition time is kept while the status is unchanged and moves when it flips
        let old_time = Time(k8s_openapi::jiff::Timestamp::UNIX_EPOCH);
        let old = new_condition(
            wp.metadata.generation,
            None,
            CONDITION_STATUS_FALSE.to_string(),
            String::new(),
            String::new(),
        );
        let old = Condition {
            last_transition_time: old_time.clone(),
            ..old
        };

        let same = new_condition(
            wp.metadata.generation,
            Some(&old),
            CONDITION_STATUS_FALSE.to_string(),
            String::new(),
            String::new(),
        );
        assert_eq!(same.last_transition_time, old_time);

        let flipped = new_condition(
            wp.metadata.generation,
            Some(&old),
            CONDITION_STATUS_TRUE.to_string(),
            String::new(),
            String::new(),
        );
        assert_ne!(flipped.last_transition_time, old_time);
    }

    #[test]
    fn test_references() {
        const NAMESPACE: &str = "test-namespace";
        const CM_NAME: &str = "test-html";

        let new_cm = |namespace: &str, name: &str| ConfigMap {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                namespace: Some(namespace.to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        let mut inline_html_wp = new_webpage();
        inline_html_wp.metadata.namespace = Some(NAMESPACE.to_string());

        let mut html_from_wp = inline_html_wp.clone();
        html_from_wp.metadata.name = Some("from-config-map".to_string());
        html_from_wp.spec.html = None;
        html_from_wp.spec.html_from = Some(HtmlFrom {
            config_map_name: CM_NAME.to_string(),
        });

        let (store, mut writer) = kube::runtime::reflector::store();
        for w in [&inline_html_wp, &html_from_wp] {
            writer.apply_watcher_event(&kube::runtime::watcher::Event::Apply(w.clone()));
        }

        assert_eq!(
            references(&store, &new_cm(NAMESPACE, CM_NAME)),
            vec![ObjectRef::from(&html_from_wp)],
            "only the Webpage whose htmlFrom names the ConfigMap; inline html refers to none"
        );
        assert!(
            references(&store, &new_cm("other-namespace", CM_NAME)).is_empty(),
            "same name in another namespace"
        );
        assert!(
            references(&store, &new_cm(NAMESPACE, "other-name")).is_empty(),
            "another ConfigMap in the same namespace"
        );
    }

    #[test]
    fn test_created_by() {
        let new_meta = |namespace: Option<&str>, name: &str| ObjectMeta {
            name: Some(name.to_string()),
            namespace: namespace.map(str::to_string),
            ..Default::default()
        };

        let wp = new_webpage();
        let mut waiting_wp = new_webpage();
        waiting_wp.metadata.namespace = Some("waiting-namespace".to_string());
        let mut other_wp = new_webpage();
        other_wp.metadata.name = Some("other-name".to_string());

        let (store, mut writer) = kube::runtime::reflector::store();
        for w in [&wp, &waiting_wp, &other_wp] {
            writer.apply_watcher_event(&kube::runtime::watcher::Event::Apply(w.clone()));
        }

        let sorted = |mut refs: Vec<ObjectRef<Webpage>>| {
            refs.sort_by_key(ToString::to_string);
            refs
        };
        let same_name = sorted(vec![ObjectRef::from(&wp), ObjectRef::from(&waiting_wp)]);

        assert_eq!(
            sorted(created_by(
                &store,
                &new_meta(Some(EXPECTED_NAMESPACE), WP_NAME)
            )),
            same_name,
            "the Webpage bound to the URL and the one waiting for it"
        );
        assert!(
            created_by(
                &store,
                &new_meta(Some(EXPECTED_NAMESPACE), "kube-root-ca.crt")
            )
            .is_empty(),
            "another object in the Webpage's namespace"
        );
        assert!(
            created_by(&store, &new_meta(Some("other-namespace"), WP_NAME)).is_empty(),
            "same name in another namespace"
        );
        assert_eq!(
            sorted(created_by(&store, &new_meta(None, EXPECTED_NAMESPACE))),
            same_name,
            "the Webpage's Namespace"
        );
        assert!(
            created_by(&store, &new_meta(None, WP_NAME)).is_empty(),
            "a cluster-scoped object that isn't the Webpage's Namespace"
        );
    }

    #[test]
    fn test_is_bound_by() {
        let wp = new_webpage();

        assert!(is_bound_by(&new_namespace(WP_NAMESPACE, WP_NAME), &wp));
        assert!(
            !is_bound_by(&new_namespace("other-namespace", WP_NAME), &wp),
            "same name in another namespace"
        );
        assert!(
            !is_bound_by(&Namespace::default(), &wp),
            "no label: made before it, or by someone else"
        );
    }

    #[test]
    fn test_new_url_in_use_status() {
        let wp = new_webpage();

        let status = new_url_in_use_status(
            &wp,
            &WebpageStatus::default(),
            &new_namespace("other-namespace", WP_NAME),
        );
        let condition = &status.conditions[0];
        assert_eq!(condition.status, CONDITION_STATUS_FALSE);
        assert_eq!(condition.reason, CONDITION_REASON_URL_IN_USE);
        assert_eq!(
            condition.message,
            format!(
                "https://{WP_NAME}.ephemeral-roles.net is already bound to Webpage other-namespace/{WP_NAME}"
            )
        );

        let status = new_url_in_use_status(&wp, &WebpageStatus::default(), &Namespace::default());
        assert!(
            status.conditions[0]
                .message
                .ends_with("bound to another Webpage")
        );
    }

    fn new_deployment_status(
        observed_generation: Option<i64>,
        ready_replicas: Option<i32>,
    ) -> DeploymentStatus {
        DeploymentStatus {
            observed_generation,
            ready_replicas,
            ..Default::default()
        }
    }

    fn new_webpage() -> Webpage {
        let mut wp = Webpage::new(
            WP_NAME,
            WebpageSpec {
                html: Some(EXPECTED_HTML.to_string()),
                replicas: EXPECTED_REPLICAS,
                ..Default::default()
            },
        );
        wp.metadata.namespace = Some(WP_NAMESPACE.to_string());
        wp.metadata.uid = Some(UID.to_string());
        wp
    }

    fn new_namespace_controller_ref() -> OwnerReference {
        let mut ns = new_namespace(WP_NAMESPACE, WP_NAME);
        ns.metadata.uid = Some(UID.to_string());
        ns.controller_owner_ref(&())
            .expect("the namespace has a uid")
    }
}
