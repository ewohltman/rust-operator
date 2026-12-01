use futures::StreamExt;
use gateway_api::httproutes::HttpRoute;
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{ConfigMap, Namespace, Service};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use k8s_openapi::serde::Serialize;
use kube::api::entry::Entry;
use kube::api::{DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::runtime::controller::{Action, Error};
use kube::runtime::events::{Event, EventType, Recorder};
use kube::runtime::finalizer::Event::{Apply, Cleanup};
use kube::runtime::reflector::ObjectRef;
use kube::runtime::{Controller, finalizer, watcher};
use kube::{Api, Client, Resource, ResourceExt};
use rust_operator::{
    CONDITION_REASON_HTML_TOO_LARGE, Context, FINALIZER_NAME, INDEX_FILE, MANAGER, PermanentError,
    ReconcileError, ReconcileResult, TransientError, Webpage, WebpageStatus,
    new_config_map_key_not_found_status, new_config_map_not_found_status, new_status,
    ready_condition, references,
};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info, warn};

#[tracing::instrument(skip_all)]
async fn reconcile(wp: Arc<Webpage>, ctx: Arc<Context>) -> ReconcileResult<Action> {
    info!("reconcile start");

    finalizer::finalizer(
        &Api::<Webpage>::namespaced(
            ctx.client.clone(),
            &ResourceExt::namespace(wp.as_ref()).ok_or(PermanentError::EmptyNamespace)?,
        ),
        FINALIZER_NAME,
        wp,
        |event| async {
            match event {
                Apply(wp) => Box::pin(apply(&wp, &ctx)).await,
                Cleanup(wp) => cleanup(&wp, &ctx).await,
            }
        },
    )
    .await
    .map_err(|err| match err {
        finalizer::Error::ApplyFailed(err) | finalizer::Error::CleanupFailed(err) => err,
        finalizer::Error::AddFinalizer(err) => ReconcileError::AddFinalizer(err),
        finalizer::Error::RemoveFinalizer(err) => ReconcileError::RemoveFinalizer(err),
        finalizer::Error::UnnamedObject => ReconcileError::UnnamedObject,
        finalizer::Error::InvalidFinalizer => ReconcileError::InvalidFinalizer,
    })
}

#[must_use]
fn error_policy(_wp: Arc<Webpage>, err: &ReconcileError, _ctx: Arc<Context>) -> Action {
    match err {
        ReconcileError::PermanentError(_)
        | ReconcileError::UnnamedObject
        | ReconcileError::InvalidFinalizer => Action::await_change(),
        ReconcileError::TransientError(_)
        | ReconcileError::AddFinalizer(_)
        | ReconcileError::RemoveFinalizer(_) => Action::requeue(Duration::from_secs(5)),
    }
}

#[tracing::instrument(skip_all)]
async fn apply(wp: &Webpage, ctx: &Context) -> ReconcileResult<Action> {
    info!("apply");

    let (namespace, name, controller_ref) = namespace_name_ref(wp)?;

    register(ctx, &namespace, &name).await?;

    let wp_api = Api::<Webpage>::namespaced(ctx.client.clone(), &namespace);
    let wp_status = wp.status.clone().unwrap_or_default();
    let params = PatchParams::apply(MANAGER).force();

    if let Some(action) =
        check_max_bytes(wp, ctx, wp_api.clone(), &name, &params, &wp_status).await?
    {
        return Ok(action);
    }

    let target_ns = rust_operator::new_namespace(&name, &controller_ref);
    let target_ns_name = target_ns.name_any();

    apply_resource(
        Api::<Namespace>::all(ctx.client.clone()),
        &target_ns_name,
        &params,
        target_ns,
    )
    .await?;

    let ns = Api::<Namespace>::all(ctx.client.clone())
        .get(&target_ns_name)
        .await
        .map_err(TransientError::GetNamespace)?;

    let owner_ref = ns
        .controller_owner_ref(&())
        .ok_or(PermanentError::EmptyControllerOwnerReference)?;

    let (action, html) = get_html(wp, &wp_status, ctx, &namespace, &name, &params).await?;
    if let Some(action) = action {
        return Ok(action);
    }

    let results: [Result<(), ReconcileError>; 4] = tokio::join!(
        apply_resource(
            Api::<ConfigMap>::namespaced(ctx.client.clone(), &target_ns_name),
            &name,
            &params,
            rust_operator::new_config_map(&name, &owner_ref, &html),
        ),
        apply_resource(
            Api::<Deployment>::namespaced(ctx.client.clone(), &target_ns_name),
            &name,
            &params,
            rust_operator::new_deployment(wp, &name, &owner_ref),
        ),
        apply_resource(
            Api::<Service>::namespaced(ctx.client.clone(), &target_ns_name),
            &name,
            &params,
            rust_operator::new_service(&name, &owner_ref),
        ),
        apply_resource(
            Api::<HttpRoute>::namespaced(ctx.client.clone(), &target_ns_name),
            &name,
            &params,
            rust_operator::new_http_route(&name, &owner_ref),
        )
    )
    .into();

    for res in results {
        res?;
    }

    let dep_api = Api::<Deployment>::namespaced(ctx.client.clone(), &target_ns_name);
    let dep_status = dep_api
        .get(&name)
        .await
        .map_err(TransientError::GetDeployment)?
        .status
        .unwrap_or_default();

    apply_status::<Webpage, WebpageStatus>(
        wp_api,
        &name,
        &params,
        new_status(wp, &wp_status, &dep_status),
    )
    .await?;

    Ok(Action::requeue(Duration::from_secs(300)))
}

async fn get_html(
    wp: &Webpage,
    wp_status: &WebpageStatus,
    ctx: &Context,
    namespace: &str,
    name: &str,
    params: &PatchParams,
) -> Result<(Option<Action>, String), ReconcileError> {
    let wp_api = Api::<Webpage>::namespaced(ctx.client.clone(), namespace);

    let Some(html) = wp.spec.html.as_ref() else {
        if let Some(html_from) = wp.spec.html_from.as_ref() {
            return match Api::<ConfigMap>::namespaced(ctx.client.clone(), namespace)
                .get(&html_from.config_map_name)
                .await
            {
                Ok(cm) => {
                    if let Some(data) = cm.data
                        && let Some(html) = data.get(INDEX_FILE)
                    {
                        return Ok((None, html.clone()));
                    }

                    apply_status::<Webpage, WebpageStatus>(
                        wp_api,
                        name,
                        params,
                        new_config_map_key_not_found_status(wp.metadata.generation, wp_status),
                    )
                    .await?;

                    Ok((Some(Action::await_change()), String::new()))
                }
                Err(kube::Error::Api(status)) if status.is_not_found() => {
                    apply_status::<Webpage, WebpageStatus>(
                        wp_api,
                        name,
                        params,
                        new_config_map_not_found_status(wp.metadata.generation, wp_status),
                    )
                    .await?;

                    Ok((Some(Action::await_change()), String::new()))
                }
                Err(err) => Err(TransientError::GetConfigMap(err))?,
            };
        }
        Err(PermanentError::NoHtmlSource)?
    };

    Ok((None, html.clone()))
}

async fn cleanup(wp: &Webpage, ctx: &Context) -> ReconcileResult<Action> {
    let (namespace, name, controller_ref) = namespace_name_ref(wp)?;
    deregister(ctx, &namespace, &name).await?;

    let target_ns = rust_operator::new_namespace(&name, &controller_ref);
    let target_ns_name = target_ns.name_any();

    match Api::<Namespace>::all(ctx.client.clone())
        .delete(&target_ns_name, &DeleteParams::default())
        .await
    {
        Ok(_) => Ok(Action::await_change()),
        Err(kube::Error::Api(status)) if status.is_not_found() => Ok(Action::await_change()),
        Err(err) => Err(ReconcileError::from(TransientError::DeleteNamespace(err))),
    }
}

async fn apply_resource<K>(
    api: Api<K>,
    name: &str,
    params: &PatchParams,
    resource: K,
) -> Result<(), ReconcileError>
where
    K: Debug,
    K: Clone,
    K: Resource + Serialize + DeserializeOwned,
    <K as kube::Resource>::DynamicType: Default,
{
    info!("apply");

    api.patch(name, params, &Patch::Apply(resource))
        .await
        .map_err(|source| TransientError::Patch {
            kind: K::kind(&<K as Resource>::DynamicType::default()).to_string(),
            target: target(api.namespace(), name),
            source: Box::new(source),
        })?;

    Ok(())
}

async fn apply_status<K, S>(
    api: Api<K>,
    name: &str,
    params: &PatchParams,
    status: S,
) -> Result<(), ReconcileError>
where
    K: Debug,
    K: Clone,
    K: Resource + Serialize + DeserializeOwned,
    <K as kube::Resource>::DynamicType: Default,
    S: Serialize,
{
    info!("apply status");

    let dynamic_resource = <K as Resource>::DynamicType::default();
    let api_version = K::api_version(&dynamic_resource);
    let kind = K::kind(&dynamic_resource);
    let data = serde_json::json!({
    "apiVersion": api_version,
    "kind": kind,
    "status": serde_json::to_value(status).map_err(PermanentError::Serde)?
    });

    api.patch_status(name, params, &Patch::Apply(data))
        .await
        .map_err(|source| {
            ReconcileError::from(TransientError::PatchStatus {
                kind: kind.to_string(),
                target: target(api.namespace(), name),
                source: Box::new(source),
            })
        })?;

    Ok(())
}

fn namespace_name_ref(wp: &Webpage) -> Result<(String, String, OwnerReference), PermanentError> {
    let controller_ref = wp
        .controller_owner_ref(&())
        .ok_or(PermanentError::EmptyControllerOwnerReference)?;

    let namespace = ResourceExt::namespace(wp).ok_or(PermanentError::EmptyNamespace)?;
    let name = wp.name_any();

    Ok((namespace, name, controller_ref))
}

fn target(ns: Option<&str>, name: &str) -> String {
    match ns {
        Some(ns) => format!("{ns}/{name}"),
        None => name.to_string(),
    }
}

const DEFAULT_NAMESPACE: &str = "default";
const WEBPAGE_INDEX: &str = "webpage-index";

#[tracing::instrument(skip_all)]
async fn register(ctx: &Context, namespace: &str, name: &str) -> ReconcileResult<()> {
    info!("register");

    let params = PostParams {
        field_manager: Some(MANAGER.to_string()),
        ..Default::default()
    };

    let cm_api = Api::<ConfigMap>::namespaced(ctx.client.clone(), DEFAULT_NAMESPACE);
    cm_api
        .entry(WEBPAGE_INDEX)
        .await
        .map_err(TransientError::GetConfigMap)
        .map_err(ReconcileError::TransientError)?
        .or_insert(ConfigMap::default)
        .and_modify(|cm| {
            cm.data
                .get_or_insert_with(BTreeMap::default)
                .insert(format!("{namespace}.{name}"), "true".to_string());
        })
        .commit(&params)
        .await
        .map_err(TransientError::CommitConfigMap)
        .map_err(ReconcileError::TransientError)
}

#[tracing::instrument(skip_all)]
async fn deregister(ctx: &Context, namespace: &str, name: &str) -> ReconcileResult<()> {
    info!("deregister");

    let params = PostParams {
        field_manager: Some(MANAGER.to_string()),
        ..Default::default()
    };

    let cm_api = Api::<ConfigMap>::namespaced(ctx.client.clone(), DEFAULT_NAMESPACE);
    let entry = cm_api
        .entry(WEBPAGE_INDEX)
        .await
        .map_err(TransientError::GetConfigMap)
        .map_err(ReconcileError::TransientError)?;

    match entry {
        Entry::Vacant(_) => Ok(()),
        Entry::Occupied(mut entry) => {
            if let Some(data) = entry.get_mut().data.as_mut()
                && data.remove(&format!("{namespace}.{name}")).is_some()
            {
                return entry
                    .commit(&params)
                    .await
                    .map_err(|err| ReconcileError::from(TransientError::CommitConfigMap(err)));
            }

            Ok(())
        }
    }
}

async fn check_max_bytes(
    wp: &Webpage,
    ctx: &Context,
    wp_api: Api<Webpage>,
    name: &str,
    params: &PatchParams,
    wp_status: &WebpageStatus,
) -> ReconcileResult<Option<Action>> {
    match wp.spec.html {
        None => Ok(None),
        Some(ref html) => {
            if html.len() <= rust_operator::MAX_HTML_BYTES {
                return Ok(None);
            }

            if ready_condition(wp_status)
                .is_some_and(|c| c.reason == CONDITION_REASON_HTML_TOO_LARGE)
            {
                return Ok(Some(Action::await_change()));
            }

            apply_status::<Webpage, WebpageStatus>(
                wp_api,
                name,
                params,
                rust_operator::new_too_large_status(wp.metadata.generation, wp_status, html),
            )
            .await?;

            ctx.recorder
                .publish(
                    &Event {
                        type_: EventType::Warning,
                        reason: CONDITION_REASON_HTML_TOO_LARGE.to_string(),
                        note: Some(format!(
                            "html is {} bytes, max {}",
                            html.len(),
                            rust_operator::MAX_HTML_BYTES
                        )),
                        action: "Reconcile".to_string(),
                        secondary: None,
                    },
                    &wp.object_ref(&()),
                )
                .await
                .unwrap_or_else(|err| warn!(%err, "error publishing event"));

            Ok(Some(Action::await_change()))
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    rust_operator::init_tracing_default(false)?;

    let client = Client::try_default().await?;
    let api = Api::<Webpage>::all(client.clone());

    match api.list(&ListParams::default().limit(1)).await {
        Ok(_) => {}
        Err(kube::Error::Api(status)) if status.is_not_found() => {
            return Err(anyhow::anyhow!(
                "crd not found. run `make crd && kubectl apply -f manifests/crd.json`"
            ));
        }
        Err(err) => return Err(anyhow::anyhow!(err)),
    }

    let config = watcher::Config {
        label_selector: Some(rust_operator::managed_by_label_selector()),
        ..Default::default()
    };

    let ctrl = Controller::new(api, watcher::Config::default())
        .shutdown_on_signal()
        .owns(Api::<Namespace>::all(client.clone()), config.clone())
        .owns(Api::<ConfigMap>::all(client.clone()), config.clone())
        .owns(Api::<Deployment>::all(client.clone()), config.clone())
        .owns(Api::<Service>::all(client.clone()), config.clone())
        .owns(Api::<HttpRoute>::all(client.clone()), config);
    let store = ctrl.store();

    // No label selector: the ConfigMaps that `htmlFrom` names belong to users, not the operator.
    let all = watcher::Config::default();
    ctrl.watches(Api::<ConfigMap>::all(client.clone()), all, move |cm| {
        store
            .state()
            .into_iter()
            .filter(move |wp| references(wp, &cm))
            .map(|wp| ObjectRef::from(&*wp))
    })
    .run(
        reconcile,
        error_policy,
        Arc::new(Context {
            recorder: Recorder::new(client.clone(), MANAGER.into()),
            client,
        }),
    )
    .for_each(|result| {
        match result {
            Ok((obj_ref, action)) => {
                info!(obj_ref = %obj_ref, action = ?action, "reconcile complete");
            }
            Err(err) => match err {
                Error::ObjectNotFound(obj_ref) => debug!(%obj_ref, "object not found"),
                Error::ReconcilerFailed(err, obj_ref) => {
                    error!(%obj_ref, err = &err as &dyn std::error::Error, "reconcile error");
                }
                Error::QueueError(err) => {
                    error!(err = &err as &dyn std::error::Error, "queue error");
                }
                Error::RunnerError(err) => {
                    error!(err = &err as &dyn std::error::Error, "runner error");
                }
            },
        }

        futures::future::ready(())
    })
    .await;

    Ok(())
}
