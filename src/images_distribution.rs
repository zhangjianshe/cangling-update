//! Only used by the v1 distribution endpoint, on both master and workers.
use super::{canonical_image_name, ctr_output, import_tar, AppState, FsPath, ImageTargets};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::time::{sleep, timeout};

const PIN: &str = "io.cri-containerd.pinned=pinned";

pub(super) struct Outcome {
    pub skipped: bool,
    pub warning: Option<String>,
}

impl Outcome {
    pub fn status(&self) -> &'static str {
        if self.skipped {
            "already_present"
        } else {
            "imported"
        }
    }

    // Preserve the original worker progress messages when there is no warning.
    pub fn message(&self) -> String {
        match &self.warning {
            Some(warning) => format!("{}\n{warning}", self.status()),
            None => self.status().into(),
        }
    }

    pub fn from_message(message: &str) -> Self {
        let mut lines = message.splitn(2, '\n');
        Self {
            skipped: lines.next() == Some("already_present"),
            warning: lines.next().map(str::to_owned),
        }
    }
}

async fn images_command(args: &[&str]) -> Result<String> {
    let output = timeout(Duration::from_secs(60), ctr_output(args))
        .await
        .context("ctr 镜像查询或标记超时")??;
    Ok(String::from_utf8(output.stdout)?)
}

fn has_pin(labels: &str) -> bool {
    labels.trim().split(',').any(|label| label == PIN)
}

// Match the exact name first, then allow containerd's Docker Hub normalization.
// The map keys are the actual local names to check and label.
fn match_targets(
    listing: &str,
    targets: &ImageTargets,
    imported: bool,
) -> Result<BTreeMap<String, (String, bool)>> {
    ensure!(!targets.is_empty(), "缺少预期镜像清单");
    let mut rows = BTreeMap::new();
    for line in listing.lines() {
        let mut fields = line.split_whitespace();
        if let (Some(name), Some(_), Some(digest)) = (fields.next(), fields.next(), fields.next()) {
            if digest.starts_with("sha256:") {
                rows.insert(name, (digest, fields.any(has_pin)));
            }
        }
    }
    let mut matched = BTreeMap::new();
    for (name, digests) in targets {
        let (&actual, &(digest, pinned)) = rows
            .get_key_value(name.as_str())
            .or_else(|| {
                rows.iter()
                    .find(|(key, _)| canonical_image_name(key) == canonical_image_name(name))
            })
            .with_context(|| format!("k8s.io 中缺少镜像 {name}"))?;
        // Never skip an older Docker archive on the strength of a tag alone.
        ensure!(
            if digests.is_empty() {
                imported
            } else {
                digests.iter().any(|d| d == digest)
            },
            "镜像 {name} 的本地摘要 {digest} 与 TAR 不匹配"
        );
        matched.insert(actual.to_owned(), (digest.to_owned(), pinned));
    }
    Ok(matched)
}

async fn verify(targets: &ImageTargets, imported: bool) -> Result<Vec<String>> {
    let listing = images_command(&["images", "list"]).await?;
    let matched = match_targets(&listing, targets, imported)?;
    // Only check this batch: unrelated or incomplete images must not block it.
    // The full output distinguishes complete content from snapshotter unpack state.
    let filters: Vec<_> = matched
        .keys()
        .map(|name| format!("name==\"{name}\""))
        .collect();
    let mut args = vec!["images", "check"];
    args.extend(filters.iter().map(String::as_str));
    let report = images_command(&args)
        .await
        .context("ctr images check 失败")?;
    let mut complete = BTreeMap::new();
    for line in report.lines() {
        let mut fields = line.split_whitespace();
        if let (Some(name), Some(_), Some(digest), Some("complete")) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        {
            complete.insert(name, digest);
        }
    }
    let mut unpinned = Vec::new();
    for (name, (digest, pinned)) in matched {
        ensure!(
            complete.get(name.as_str()).copied() == Some(digest.as_str()),
            "ctr 未确认镜像 {name} 的本机平台内容完整"
        );
        if !pinned {
            unpinned.push(name);
        }
    }
    Ok(unpinned)
}

async fn pin(unpinned: Vec<String>, skipped: bool) -> Outcome {
    let mut failed = Vec::new();
    for name in unpinned {
        let args = ["images", "label", &name, PIN];
        if images_command(&args)
            .await
            .is_ok_and(|labels| has_pin(&labels))
        {
            continue;
        }
        sleep(Duration::from_millis(250)).await;
        if !images_command(&args)
            .await
            .is_ok_and(|labels| has_pin(&labels))
        {
            failed.push(name);
        }
    }
    let warning = (!failed.is_empty())
        .then(|| format!("镜像已就绪，未能确认防回收标签：{}", failed.join("、")));
    Outcome { skipped, warning }
}

pub(super) async fn reuse(state: &AppState, targets: &ImageTargets) -> Option<Outcome> {
    let _guard = state.image_runtime_import_lock.lock().await;
    let unpinned = verify(targets, false).await.ok()?;
    Some(pin(unpinned, true).await)
}

pub(super) async fn import_and_confirm(
    state: &AppState,
    path: &FsPath,
    platform: &str,
    targets: &ImageTargets,
) -> Result<Outcome> {
    let _guard = state.image_runtime_import_lock.lock().await;
    if let Ok(unpinned) = verify(targets, false).await {
        return Ok(pin(unpinned, true).await);
    }

    // Retry from the same verified file, never from a registry. A failed
    // command may still have installed all requested OCI references.
    for attempt in 1..=2 {
        let result = import_tar(path, Some(platform)).await;
        let mut verified = verify(targets, result.is_ok()).await;
        for delay in [250, 750, 2000, 3000, 4000] {
            if verified.is_ok() || result.is_err() {
                break;
            }
            sleep(Duration::from_millis(delay)).await;
            verified = verify(targets, true).await;
        }
        match verified {
            Ok(unpinned) => return Ok(pin(unpinned, false).await),
            Err(error) => {
                let reason = match result {
                    Ok(()) => error.to_string(),
                    Err(import) => format!("{import}，{error}"),
                };
                ensure!(attempt < 2, "重试导入后仍未就绪：{reason}");
                tracing::warn!(%reason, "将从本地 TAR 重试导入");
                sleep(Duration::from_secs(1)).await;
            }
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_index_or_platform_manifest_but_not_config_or_another_tag() {
        let expected = ImageTargets::from([(
            "busybox:1".into(),
            vec!["sha256:index".into(), "sha256:manifest".into()],
        )]);
        for digest in ["sha256:index", "sha256:manifest"] {
            let listing = format!(
                "docker.io/library/busybox:1 type {digest} 1 MiB linux/amd64 other=x,{PIN}"
            );
            let matched = match_targets(&listing, &expected, false).unwrap();
            assert!(matched["docker.io/library/busybox:1"].1);
        }
        for listing in [
            "busybox:1 type sha256:config",
            "busybox:10 type sha256:index",
            "busybox:1 type sha256:old\ndocker.io/library/busybox:1 type sha256:index",
        ] {
            assert!(match_targets(listing, &expected, true).is_err());
        }
    }

    #[test]
    fn docker_save_requires_successful_import_before_accepting_local_digest() {
        let expected = ImageTargets::from([("hub.example/map:1".into(), Vec::new())]);
        let listing = "hub.example/map:1 type sha256:generated 1 MiB linux/amd64 -";
        assert!(match_targets(listing, &expected, false).is_err());
        let matched = match_targets(listing, &expected, true).unwrap();
        assert!(!matched["hub.example/map:1"].1);
        assert!(match_targets("", &expected, true).is_err());
    }
}
