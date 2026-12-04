//! 只生成应用缓存副本，绝不修改用户图片。
use std::{
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tauri::Manager;

static PREVIEW_LIMIT: OnceLock<tokio::sync::Semaphore> = OnceLock::new();

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageInfo {
    path: String,
    canonical_path: Option<String>,
    bytes: Option<u64>,
    format: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    error: Option<String>,
}

async fn dimensions(path: &Path) -> (Option<u32>, Option<u32>) {
    match yali_core::pipeline::probe_dims(path).await {
        Some((width, height)) => (Some(width), Some(height)),
        None => (None, None),
    }
}

#[tauri::command]
pub async fn inspect_images(paths: Vec<String>) -> Vec<ImageInfo> {
    let mut results = Vec::new();
    for path in paths {
        let mut info = ImageInfo {
            path: path.clone(),
            canonical_path: None,
            bytes: None,
            format: None,
            width: None,
            height: None,
            error: None,
        };
        let result = (|| -> anyhow::Result<PathBuf> {
            anyhow::ensure!(Path::new(&path).is_absolute(), "图片必须使用绝对路径");
            let canonical = std::fs::canonicalize(&path)?;
            info.canonical_path = Some(canonical.to_string_lossy().into_owned());
            let metadata = std::fs::metadata(&canonical)?;
            anyhow::ensure!(metadata.is_file(), "请选择图片文件，不支持目录递归导入");
            info.bytes = Some(metadata.len());
            info.format = Some(yali_core::pipeline::sniff(&canonical)?.to_string());
            Ok(canonical)
        })();
        match result {
            Ok(canonical) if info.format.as_deref() == Some("svg") => {
                match yali_core::svg::dimensions(&canonical).await {
                    Ok((width, height)) => { info.width = Some(width); info.height = Some(height); }
                    Err(error) => {
                        yali_core::diagnostics::record_error("inspect", Path::new(&path), None, &error);
                        info.error = Some(format!("{error:#}"));
                    }
                }
            }
            Ok(canonical) => (info.width, info.height) = dimensions(&canonical).await,
            Err(error) => {
                yali_core::diagnostics::record_error("inspect", Path::new(&path), None, &error);
                info.error = Some(format!("{error:#}"));
            }
        }
        results.push(info);
    }
    results
}

#[derive(Default)]
pub struct PreviewLeases(std::sync::Mutex<std::collections::HashMap<String, std::fs::File>>);

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    path: String,
    lease_id: String,
}

struct StagedPreview(PathBuf);
impl Drop for StagedPreview {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub async fn generate(
    path: String,
    max_edge: u32,
    cache: PathBuf,
    scope: &tauri::scope::fs::Scope,
) -> Result<(String, std::fs::File), String> {
    let result = generate_inner(&path, max_edge, cache, scope).await;
    if let Err(error) = &result {
        yali_core::diagnostics::record_error("preview", Path::new(&path), None, error);
    }
    result.map_err(|error| format!("{error:#}"))
}

async fn generate_inner(
    path: &str,
    max_edge: u32,
    cache: PathBuf,
    scope: &tauri::scope::fs::Scope,
) -> anyhow::Result<(String, std::fs::File)> {
    if ![0, 192].contains(&max_edge) {
        anyhow::bail!("不支持的预览尺寸");
    }
    let _permit = PREVIEW_LIMIT
        .get_or_init(|| tokio::sync::Semaphore::new(2))
        .acquire()
        .await?;
    let source = std::fs::canonicalize(&path)?;
    let metadata = std::fs::metadata(&source)?;
    if !metadata.is_file() {
        anyhow::bail!("请选择图片文件");
    }
    let root = cache.parent().ok_or_else(|| anyhow::anyhow!("无效缓存目录"))?.to_path_buf();
    let guard_root = root.clone();
    let _guard = tokio::task::spawn_blocking(move || yali_core::cache::lock(&guard_root))
        .await??;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut hash);
    metadata.len().hash(&mut hash);
    metadata.modified().ok().hash(&mut hash);
    max_edge.hash(&mut hash);
    std::fs::create_dir_all(&cache)?;
    if cache.is_symlink() {
        anyhow::bail!("预览目录不能是符号链接");
    }
    let target = cache.join(format!("{:016x}.png", hash.finish()));
    if target.is_symlink() { anyhow::bail!("预览文件不能是符号链接"); }
    if !target.is_file() {
        // 生成期间 maintenance 锁阻止并发清理，取消/失败清理临时文件。
        let temporary = cache.join(format!("preview-{}.png", std::process::id()));
        let _staged = StagedPreview(temporary.clone());
        if yali_core::pipeline::sniff(&source).ok() == Some(yali_core::pipeline::InputFormat::Svg) {
            let resize = yali_core::Resize {
                mode: if max_edge == 0 { yali_core::ResizeMode::None } else { yali_core::ResizeMode::ShrinkOnly },
                max_width: (max_edge > 0).then_some(max_edge),
                max_height: (max_edge > 0).then_some(max_edge),
                svg_scale: 1,
                ..yali_core::Resize::default()
            };
            yali_core::svg::render(&source, &temporary, &resize).await?;
        } else {
            #[cfg(target_os = "macos")]
            let program = PathBuf::from("/usr/bin/sips");
            #[cfg(target_os = "macos")]
            let args = {
                let mut args = vec!["-s".into(), "format".into(), "png".into()];
                if max_edge > 0 { args.extend(["-Z".into(), max_edge.to_string()]); }
                args.extend([source.to_string_lossy().into_owned(), "--out".into(), temporary.to_string_lossy().into_owned()]);
                args
            };
            #[cfg(not(target_os = "macos"))]
            let program = yali_core::engines::EngineKind::Vips.sibling_binary("vips")
                .ok_or_else(|| anyhow::anyhow!("缺少包内预览引擎 vips"))?;
            #[cfg(not(target_os = "macos"))]
            let args = {
                if max_edge > 0 {
                    vec!["thumbnail".into(), source.to_string_lossy().into_owned(), temporary.to_string_lossy().into_owned(), max_edge.to_string()]
                } else {
                    vec!["autorot".into(), source.to_string_lossy().into_owned(), temporary.to_string_lossy().into_owned()]
                }
            };
            yali_core::engines::registry::run_plan(&yali_core::engines::registry::SubprocessPlan { program, args }).await?;
        }
        anyhow::ensure!(temporary.is_file(), "预览引擎未生成 PNG 图片");
        std::fs::rename(&temporary, &target)?;
    }
    let lease = std::fs::OpenOptions::new().read(true).write(true).open(&target)?;
    lease.lock_shared()?;
    lease
        .set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()))?;
    scope.allow_file(&target)?;
    yali_core::cache::prune_locked(
        &root,
        false,
        yali_core::cache::LIMIT_BYTES,
        yali_core::cache::MAX_AGE,
        std::time::SystemTime::now(),
    )?;
    Ok((target.to_string_lossy().into_owned(), lease))
}

#[tauri::command]
pub async fn image_preview(
    app: tauri::AppHandle,
    path: String,
    max_edge: u32,
) -> Result<Preview, String> {
    let cache = yali_core::cache::root()
        .map_err(|e| e.to_string())?
        .join("previews");
    let (path, lease) = generate(path, max_edge, cache, &app.asset_protocol_scope()).await?;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let lease_id = NEXT
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .to_string();
    app.state::<PreviewLeases>()
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .insert(lease_id.clone(), lease);
    Ok(Preview { path, lease_id })
}

#[tauri::command]
pub async fn release_preview(app: tauri::AppHandle, lease_id: String) -> Result<(), String> {
    app.state::<PreviewLeases>()
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .remove(&lease_id);
    maintain(false).await?;
    Ok(())
}

#[tauri::command]
pub fn image_source(app: tauri::AppHandle, path: String) -> Result<String, String> {
    let result = (|| -> anyhow::Result<String> {
        let canonical = std::fs::canonicalize(&path)?;
        yali_core::pipeline::sniff(&canonical)?;
        app.asset_protocol_scope().allow_file(&canonical)?;
        Ok(canonical.to_string_lossy().into_owned())
    })();
    if let Err(error) = &result {
        yali_core::diagnostics::record_error("image_source", Path::new(&path), None, error);
    }
    result.map_err(|error| error.to_string())
}

pub async fn maintain(clear: bool) -> Result<yali_core::cache::Status, String> {
    tokio::task::spawn_blocking(move || {
        yali_core::cache::prune_at(&yali_core::cache::root()?, clear)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cache_status() -> Result<yali_core::cache::Status, String> {
    tokio::task::spawn_blocking(|| yali_core::cache::status_at(&yali_core::cache::root()?))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cache_clear() -> Result<yali_core::cache::Status, String> {
    maintain(true).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn svg_preview_failure_keeps_structured_engine_context_in_log() {
        let app = tauri::test::mock_app();
        let config = tauri::utils::config::FsScope::AllowedPaths(Vec::new());
        let scope = tauri::scope::fs::Scope::new(&app, &config).unwrap();
        let workspace = yali_core::data::TempDir::new().unwrap();
        let source = workspace.path().join("invalid-preview.svg");
        std::fs::write(&source, b"<svg xmlns='http://www.w3.org/2000/svg'>").unwrap();
        assert!(generate(source.to_string_lossy().into(), 192, workspace.path().join("cache/previews"), &scope).await.is_err());
        let log = std::fs::read_to_string(yali_core::data::root().unwrap().join("logs/errors.jsonl")).unwrap();
        let events: Vec<serde_json::Value> = log.lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| event["input"] == source.to_string_lossy().as_ref() && event["operation"] == "preview")
            .collect();
        assert_eq!(events.len(), 1);
        let engine = &events[0]["engine"];
        assert!(engine.is_object(), "预览失败丢失了结构化引擎错误：{}", events[0]);
        assert!(engine["program"].as_str().unwrap().ends_with("vipsheader"));
        assert_eq!(engine["args"][0], "-a");
        assert!(engine["args"][1].as_str().unwrap().contains("invalid-preview.svg[dpi=96]"));
        assert!(engine["exitCode"].as_i64().is_some_and(|code| code != 0));
        assert!(!engine["stderr"].as_str().unwrap().is_empty());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn svg_inspection_and_preview_use_the_same_dimensions_and_preserve_source() {
        let app = tauri::test::mock_app();
        let config = tauri::utils::config::FsScope::AllowedPaths(Vec::new());
        let scope = tauri::scope::fs::Scope::new(&app, &config).unwrap();
        let workspace = yali_core::data::TempDir::new().unwrap();
        let source = workspace.path().join("中文 空格 [图].SVG");
        let original = include_bytes!("../../fixtures/svg/static.svg");
        std::fs::write(&source, original).unwrap();
        let invalid = workspace.path().join("invalid.svg");
        std::fs::write(&invalid, b"<svg xmlns='http://www.w3.org/2000/svg'>").unwrap();
        let infos = inspect_images(vec![source.to_string_lossy().into(), invalid.to_string_lossy().into()]).await;
        assert_eq!(infos[0].format.as_deref(), Some("svg"));
        assert_eq!((infos[0].width, infos[0].height), (Some(640), Some(320)));
        assert!(infos[0].error.is_none());
        assert!(infos[1].error.is_some());
        let cache = workspace.path().join(".cache/previews");
        for (edge, expected) in [(0, (640, 320)), (192, (192, 96))] {
            let (output, lease) = generate(source.to_string_lossy().into(), edge, cache.clone(), &scope).await.unwrap();
            assert!(scope.is_allowed(&output));
            assert_eq!(yali_core::pipeline::probe_dims(Path::new(&output)).await, Some(expected));
            drop(lease);
        }
        assert_eq!(std::fs::read(source).unwrap(), original);
    }

    #[tokio::test]
    async fn inspection_is_per_item_and_preview_preserves_source() {
        let app = tauri::test::mock_app();
        // Start closed so this test measures per-file grants on both Unix and Windows.
        let test_scope = tauri::utils::config::FsScope::AllowedPaths(Vec::new());
        let scope =
            tauri::scope::fs::Scope::new(&app, &test_scope).unwrap();
        let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("../benchkit/samples/photo.jpg");
        let source = sample.to_string_lossy().into_owned();
        let info = inspect_images(vec![source.clone(), "/missing.png".into()]).await;
        assert!(info[0].error.is_none());
        assert!(info[0].width.unwrap() > 0);
        assert!(info[1].error.is_some());
        let original = std::fs::read(&sample).unwrap();
        let test_root =
            std::env::temp_dir().join(format!("yali-preview-test-{}", std::process::id()));
        let cache = test_root.join(".yali [test]/cache/previews");
        assert!(generate(source.clone(), 400, cache.clone(), &scope)
            .await
            .is_err());
        for edge in [192, 0] {
            let (preview, _lease) = generate(source.clone(), edge, cache.clone(), &scope)
                .await
                .unwrap();
            assert!(
                scope.is_allowed(&preview),
                "asset protocol denied {preview}"
            );
            // A fresh application scope must also grant an existing cache hit.
            let fresh =
                tauri::scope::fs::Scope::new(&app, &test_scope)
                    .unwrap();
            assert!(!fresh.is_allowed(&preview));
            assert_eq!(
                generate(source.clone(), edge, cache.clone(), &fresh)
                    .await
                    .unwrap()
                    .0,
                preview
            );
            assert!(fresh.is_allowed(&preview));
            assert!(!fresh.is_allowed(cache.join("unrelated.png")));
        }
        let (preview, lease) = generate(source, 192, cache.clone(), &scope).await.unwrap();
        assert_eq!(std::fs::read(sample).unwrap(), original);
        let (width, height) = dimensions(Path::new(&preview)).await;
        assert!(width.unwrap() <= 192 && height.unwrap() <= 192);
        drop(lease);
        std::fs::remove_dir_all(test_root).ok();
    }
}
