use super::{Controller, Error, Http, Path, State, auth, bad, conflict, internal, missing};
use crate::{
    cluster::{
        ingress::{Rule, RuleStatus, Target},
        valid_name,
    },
    ingress::{check_name, signing_key},
};
use axum::{
    Json,
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(super) async fn list(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<RuleStatus>>> {
    auth(&controller, &headers)?;
    let rows = {
        let slot = controller.db().await.map_err(internal)?;
        slot.as_ref()
            .unwrap()
            .query(
                "SELECT config FROM remu_cluster_ingress WHERE cluster=$1 ORDER BY name",
                &[&controller.0.name],
            )
            .await
            .map_err(internal)?
    };
    let rules = rows
        .into_iter()
        .map(|row| serde_json::from_value(row.get(0)))
        .collect::<Result<_, _>>()
        .map_err(internal)?;
    Ok(Json(controller.0.ingress.statuses(rules).await))
}

pub(super) async fn show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<RuleStatus>> {
    auth(&controller, &headers)?;
    let row = {
        let slot = controller.db().await.map_err(internal)?;
        slot.as_ref()
            .unwrap()
            .query_opt(
                "SELECT config FROM remu_cluster_ingress WHERE cluster=$1 AND name=$2",
                &[&controller.0.name, &name],
            )
            .await
            .map_err(internal)?
            .ok_or_else(|| missing("ingress rule not found"))?
    };
    let rule = serde_json::from_value(row.get(0)).map_err(internal)?;
    Ok(Json(rule_status(&controller, rule).await))
}

pub(super) async fn create(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(rule): Json<Rule>,
) -> Http<(StatusCode, Json<RuleStatus>)> {
    auth(&controller, &headers)?;
    let rule = save_rule(&controller, rule, false).await?;
    Ok((
        StatusCode::CREATED,
        Json(rule_status(&controller, rule).await),
    ))
}

pub(super) async fn update(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(rule): Json<Rule>,
) -> Http<Json<RuleStatus>> {
    auth(&controller, &headers)?;
    if name != rule.name {
        return Err(bad("ingress name differs from URL"));
    }
    let rule = save_rule(&controller, rule, true).await?;
    Ok(Json(rule_status(&controller, rule).await))
}

async fn rule_status(controller: &Controller, rule: Rule) -> RuleStatus {
    controller
        .0
        .ingress
        .statuses(vec![rule])
        .await
        .pop()
        .unwrap()
}

async fn save_rule(controller: &Controller, mut rule: Rule, update: bool) -> Http<Rule> {
    rule.normalize().map_err(|error| bad(error.to_string()))?;
    let cluster = &controller.0.name;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let previous = tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_ingress WHERE cluster=$1 AND name=$2",
            &[cluster, &rule.name],
        )
        .await
        .map_err(internal)?;
    check_write(previous.is_some(), update, "ingress rule")?;
    let port = i32::from(rule.external_port);
    let other = tx
        .query(
            "SELECT config->>'domain', config->>'path', certificate
         FROM remu_cluster_ingress
         WHERE cluster=$1 AND (config->>'external_port')::integer=$2 AND name<>$3",
            &[cluster, &port, &rule.name],
        )
        .await
        .map_err(internal)?;
    for row in other {
        let domain: String = row.get(0);
        let path: String = row.get(1);
        let certificate: Option<String> = row.get(2);
        if certificate.is_some() != rule.certificate.is_some() {
            return Err(conflict("an ingress port must use either HTTP or HTTPS"));
        }
        if domain == rule.domain {
            if path == rule.path {
                return Err(conflict("ingress domain, port and path are already in use"));
            }
            if certificate != rule.certificate {
                return Err(conflict(
                    "paths on the same domain and port must use the same certificate",
                ));
            }
        }
    }
    if let Some(certificate) = &rule.certificate {
        let row = tx
            .query_opt(
                "SELECT certificate_pem,private_key_pem FROM remu_cluster_ingress_certificate
             WHERE cluster=$1 AND name=$2",
                &[cluster, certificate],
            )
            .await
            .map_err(internal)?
            .ok_or_else(|| bad("ingress certificate not found"))?;
        let key = signing_key(row.get::<_, &str>(0), row.get::<_, &str>(1)).map_err(internal)?;
        check_name(&key, &rule.domain).map_err(|error| bad(error.to_string()))?;
    }
    let target = match &rule.target {
        Target::Vm { id, .. } => tx.query_opt(
            "SELECT 1 FROM remu_cluster_vm WHERE cluster=$1 AND id=$2",
            &[cluster, id],
        ).await.map_err(internal)?,
        Target::ServiceGroup { name } => tx.query_opt(
            "SELECT 1 FROM remu_cluster_service_group WHERE cluster=$1 AND name=$2 AND NOT deleting",
            &[cluster, name],
        ).await.map_err(internal)?,
    };
    if target.is_none() {
        return Err(bad("ingress target not found"));
    }
    tx.execute(
        "INSERT INTO remu_cluster_ingress(cluster,name,config) VALUES($1,$2,$3)
         ON CONFLICT(cluster,name) DO UPDATE SET config=EXCLUDED.config",
        &[
            cluster,
            &rule.name,
            &serde_json::to_value(&rule).map_err(internal)?,
        ],
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(rule)
}

fn check_write(exists: bool, update: bool, resource: &str) -> Result<(), Error> {
    match (exists, update) {
        (true, false) => Err(conflict(format!("{resource} already exists"))),
        (false, true) => Err(missing(format!("{resource} not found"))),
        _ => Ok(()),
    }
}

pub(super) async fn delete(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let count = tx
        .execute(
            "DELETE FROM remu_cluster_ingress WHERE cluster=$1 AND name=$2",
            &[&controller.0.name, &name],
        )
        .await
        .map_err(internal)?;
    if count == 0 {
        return Err(missing("ingress rule not found"));
    }
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub(super) struct CertificateInfo {
    name: String,
    fingerprint: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CertificateInput {
    name: String,
    certificate_pem: String,
    private_key_pem: String,
}

pub(super) async fn certificates(
    State(controller): State<Controller>,
    headers: HeaderMap,
) -> Http<Json<Vec<CertificateInfo>>> {
    auth(&controller, &headers)?;
    let slot = controller.db().await.map_err(internal)?;
    let rows = slot.as_ref().unwrap().query(
        "SELECT name,fingerprint FROM remu_cluster_ingress_certificate WHERE cluster=$1 ORDER BY name",
        &[&controller.0.name],
    ).await.map_err(internal)?;
    Ok(Json(
        rows.into_iter()
            .map(|row| CertificateInfo {
                name: row.get(0),
                fingerprint: row.get(1),
            })
            .collect(),
    ))
}

pub(super) async fn certificate_show(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<Json<CertificateInfo>> {
    auth(&controller, &headers)?;
    let slot = controller.db().await.map_err(internal)?;
    let row = slot.as_ref().unwrap().query_opt("SELECT name,fingerprint FROM remu_cluster_ingress_certificate WHERE cluster=$1 AND name=$2",&[&controller.0.name,&name]).await.map_err(internal)?.ok_or_else(|| missing("ingress certificate not found"))?;
    Ok(Json(CertificateInfo {
        name: row.get(0),
        fingerprint: row.get(1),
    }))
}

pub(super) async fn register_certificate(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Json(cert): Json<CertificateInput>,
) -> Http<(StatusCode, Json<CertificateInfo>)> {
    auth(&controller, &headers)?;
    let cert = save_certificate(&controller, cert, false).await?;
    Ok((StatusCode::CREATED, Json(cert)))
}

pub(super) async fn replace_certificate(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(cert): Json<CertificateInput>,
) -> Http<Json<CertificateInfo>> {
    auth(&controller, &headers)?;
    if name != cert.name {
        return Err(bad("ingress certificate name differs from URL"));
    }
    Ok(Json(save_certificate(&controller, cert, true).await?))
}

async fn save_certificate(
    controller: &Controller,
    cert: CertificateInput,
    update: bool,
) -> Http<CertificateInfo> {
    if !valid_name(&cert.name) || cert.certificate_pem.len() + cert.private_key_pem.len() > 64 << 10
    {
        return Err(bad("invalid ingress certificate name or size"));
    }
    let key = signing_key(&cert.certificate_pem, &cert.private_key_pem)
        .map_err(|error| bad(error.to_string()))?;
    let fingerprint: String = Sha256::digest(key.cert[0].as_ref())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let cluster = &controller.0.name;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    let previous = tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_ingress_certificate WHERE cluster=$1 AND name=$2",
            &[cluster, &cert.name],
        )
        .await
        .map_err(internal)?;
    check_write(previous.is_some(), update, "ingress certificate")?;
    for row in tx.query(
        "SELECT DISTINCT config->>'domain' FROM remu_cluster_ingress WHERE cluster=$1 AND certificate=$2",
        &[cluster, &cert.name],
    ).await.map_err(internal)? {
        let domain: &str = row.get(0);
        check_name(&key, domain).map_err(|_| bad(format!("replacement certificate does not cover {domain}")))?;
    }
    tx.execute(
        "INSERT INTO remu_cluster_ingress_certificate(cluster,name,certificate_pem,private_key_pem,fingerprint)
         VALUES($1,$2,$3,$4,$5)
         ON CONFLICT(cluster,name) DO UPDATE SET certificate_pem=EXCLUDED.certificate_pem,
            private_key_pem=EXCLUDED.private_key_pem,fingerprint=EXCLUDED.fingerprint",
        &[cluster, &cert.name, &cert.certificate_pem, &cert.private_key_pem, &fingerprint],
    ).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(CertificateInfo {
        name: cert.name,
        fingerprint,
    })
}

pub(super) async fn delete_certificate(
    State(controller): State<Controller>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Http<StatusCode> {
    auth(&controller, &headers)?;
    let cluster = &controller.0.name;
    let mut slot = controller.db().await.map_err(internal)?;
    let tx = slot
        .as_mut()
        .unwrap()
        .transaction()
        .await
        .map_err(internal)?;
    controller.lock(&tx).await.map_err(internal)?;
    if tx
        .query_opt(
            "SELECT 1 FROM remu_cluster_ingress WHERE cluster=$1 AND certificate=$2 LIMIT 1",
            &[cluster, &name],
        )
        .await
        .map_err(internal)?
        .is_some()
    {
        return Err(conflict("ingress certificate is in use"));
    }
    let count = tx
        .execute(
            "DELETE FROM remu_cluster_ingress_certificate WHERE cluster=$1 AND name=$2",
            &[cluster, &name],
        )
        .await
        .map_err(internal)?;
    if count == 0 {
        return Err(missing("ingress certificate not found"));
    }
    tx.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
