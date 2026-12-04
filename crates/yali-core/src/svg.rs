//! 静态 SVG 输入：统一识别、96 DPI 尺寸与透明 PNG 渲染。
use anyhow::{bail, Context, Result};
use std::path::Path;

use crate::{
    engines::{
        registry::{run_plan, SubprocessPlan},
        EngineKind,
    },
    Resize, ResizeMode,
};

/// 只检查有界文件头中的根元素，不把任意 XML 或嵌套的 <svg> 当作 SVG。
pub(crate) fn has_svg_root(head: &[u8]) -> bool {
    let mut rest = head.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(head);
    loop {
        rest = rest.trim_ascii_start();
        let terminator = if rest.starts_with(b"<?") {
            b"?>".as_slice()
        } else if rest.starts_with(b"<!--") {
            b"-->".as_slice()
        } else if rest.starts_with(b"<!DOCTYPE") {
            // DOCTYPE 的内部子集可以含 >，引号内也不能结束声明；不解析或展开实体。
            let (mut quote, mut depth) = (None, 0u32);
            let mut end = None;
            for (index, &byte) in rest.iter().enumerate().skip(9) {
                if let Some(q) = quote {
                    if byte == q {
                        quote = None;
                    }
                } else {
                    match byte {
                        b'\'' | b'"' => quote = Some(byte),
                        b'[' => depth += 1,
                        b']' => depth = depth.saturating_sub(1),
                        b'>' if depth == 0 => {
                            end = Some(index + 1);
                            break;
                        }
                        _ => {}
                    }
                }
            }
            let Some(end) = end else {
                return false;
            };
            rest = &rest[end..];
            continue;
        } else {
            return rest
                .strip_prefix(b"<svg")
                .and_then(|tail| tail.first())
                .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'));
        };
        let Some(end) = rest.windows(terminator.len()).position(|w| w == terminator) else {
            return false;
        };
        rest = &rest[end + terminator.len()..];
    }
}

/// 让 SVG loader 解释 viewBox / 百分比 / 物理单位，不自己实现 SVG 长度算法。
pub async fn dimensions(input: &Path) -> Result<(u32, u32)> {
    let program = EngineKind::Vips
        .sibling_binary("vipsheader")
        .context("SVG 尺寸检查需要包内 libvips 的 vipsheader")?;
    let args = vec!["-a".into(), format!("{}[dpi=96]", input.display())];
    let output = crate::engines::run_engine(&program, &args).await?;
    if !output.status.success() {
        return Err(
            anyhow::anyhow!("无法读取 SVG 尺寸，请检查 SVG 文件及包内 SVG 引擎").context(
                crate::diagnostics::EngineFailure::new(
                    &program,
                    &args,
                    output.status.code(),
                    &String::from_utf8_lossy(&output.stderr),
                ),
            ),
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let field = |key| {
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.trim().parse::<u32>().ok())
    };
    match (field("width:"), field("height:")) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Ok((w, h)),
        _ => bail!("SVG 没有可渲染的有效尺寸"),
    }
}

fn scale_for((width, height): (u32, u32), resize: &Resize) -> Result<f64> {
    anyhow::ensure!(
        (1..=3).contains(&resize.svg_scale),
        "SVG 导出倍率必须为 1、2 或 3"
    );
    let export_scale = f64::from(resize.svg_scale);
    if resize.mode == ResizeMode::None {
        return Ok(export_scale);
    }
    let scale = [
        resize.max_width.map(|w| f64::from(w) / f64::from(width)),
        resize.max_height.map(|h| f64::from(h) / f64::from(height)),
    ]
    .into_iter()
    .flatten()
    .reduce(f64::min)
    .unwrap_or(export_scale);
    anyhow::ensure!(scale.is_finite() && scale > 0.0, "SVG 输出尺寸必须大于 0");
    Ok(if resize.mode == ResizeMode::ShrinkOnly {
        scale.min(export_scale)
    } else {
        scale
    })
}

/// 直接按目标比例渲染，输出交给现有 PNG / JPEG 等编码器或预览缓存。
pub async fn render(input: &Path, output: &Path, resize: &Resize) -> Result<()> {
    let scale = scale_for(dimensions(input).await?, resize)?;
    let program = EngineKind::Vips
        .sibling_binary("vips")
        .context("SVG 转换需要包内 libvips 的 SVG 引擎")?;
    run_plan(&SubprocessPlan {
        program,
        args: vec![
            "svgload".into(),
            input.to_string_lossy().into(),
            output.to_string_lossy().into(),
            "--dpi".into(),
            "96".into(),
            "--scale".into(),
            scale.to_string(),
        ],
    })
    .await
    .context("SVG 渲染失败")?;
    anyhow::ensure!(output.is_file(), "SVG 引擎未生成 PNG 图片");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_root_after_prolog_without_accepting_other_xml() {
        for source in [
            "<svg/>",
            "\u{feff} \n<?xml version='1.0'?>\n<!--图标--><svg xmlns='http://www.w3.org/2000/svg'>",
            "<?xml version='1.0'?><!DOCTYPE svg PUBLIC 'a > b' 'b'><svg/>",
            "<!DOCTYPE svg [<!ENTITY x '>'>]><svg/>",
        ] {
            assert!(has_svg_root(source.as_bytes()), "{source}");
        }
        for source in [
            "<html><svg/></html>",
            "<svgish/>",
            "<!-- <svg/> -->",
            "<SVG/>",
            "<?xml?><document/>",
            "<!DOCTYPE svg [",
            "<?xml",
            "<svg",
            "",
        ] {
            assert!(!has_svg_root(source.as_bytes()), "{source}");
        }
    }

    #[test]
    fn resize_obeys_both_bounds_and_shrink_only() {
        let mut resize = Resize {
            max_width: Some(200),
            max_height: Some(200),
            svg_scale: 1,
            ..Resize::default()
        };
        assert_eq!(scale_for((640, 320), &resize).unwrap(), 0.3125);
        assert_eq!(scale_for((100, 50), &resize).unwrap(), 1.0);
        resize.mode = ResizeMode::Always;
        assert_eq!(scale_for((100, 50), &resize).unwrap(), 2.0);
        resize.mode = ResizeMode::None;
        assert_eq!(scale_for((640, 320), &resize).unwrap(), 1.0);
        resize.mode = ResizeMode::Always;
        resize.max_width = Some(0);
        assert!(scale_for((640, 320), &resize).is_err());
    }

    #[test]
    fn export_scale_applies_without_bypassing_final_size_limits() {
        for scale in [1, 2, 3] {
            let mut resize = Resize {
                svg_scale: scale,
                ..Resize::default()
            };
            assert_eq!(scale_for((640, 320), &resize).unwrap(), f64::from(scale));
            resize.mode = ResizeMode::None;
            assert_eq!(scale_for((640, 320), &resize).unwrap(), f64::from(scale));
            resize.mode = ResizeMode::ShrinkOnly;
            resize.max_width = Some(960);
            assert_eq!(
                scale_for((640, 320), &resize).unwrap(),
                f64::from(scale).min(1.5)
            );
            resize.max_height = Some(100);
            assert_eq!(scale_for((640, 320), &resize).unwrap(), 0.3125);
        }
        assert!(scale_for(
            (640, 320),
            &Resize {
                svg_scale: 4,
                ..Resize::default()
            }
        )
        .is_err());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn missing_svg_loader_reports_engine_error_without_a_png() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = crate::test_support::ENV_LOCK.lock().unwrap();
        let workspace = crate::data::TempDir::new().unwrap();
        let fake = workspace.path().join("vips");
        std::fs::write(
            &fake,
            b"#!/bin/sh\necho 'svgload: operation not found' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let input = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/svg/static.svg");
        let output = workspace.path().join("missing-loader.png");
        let previous = std::env::var_os("YALI_ENGINES_PATH");
        std::env::set_var("YALI_ENGINES_PATH", workspace.path());
        let result = render(&input, &output, &Resize::default()).await;
        match previous {
            Some(value) => std::env::set_var("YALI_ENGINES_PATH", value),
            None => std::env::remove_var("YALI_ENGINES_PATH"),
        }
        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains("svgload: operation not found"));
        assert!(error
            .downcast_ref::<crate::diagnostics::EngineFailure>()
            .is_some());
        assert!(!output.exists());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn loader_handles_units_viewbox_and_rejects_broken_documents() {
        let _lock = crate::test_support::ENV_LOCK.lock().unwrap();
        let workspace = crate::data::TempDir::new().unwrap();
        for (index, (attrs, expected)) in [
            ("width='2in' height='1in'", (192, 96)),
            ("viewBox='0 0 640 320'", (640, 320)),
            ("width='100%' height='100%' viewBox='0 0 80 40'", (80, 40)),
        ]
        .into_iter()
        .enumerate()
        {
            let input = workspace.path().join(format!("中文 空格 [{index}].svg"));
            std::fs::write(&input, format!("<svg xmlns='http://www.w3.org/2000/svg' {attrs}><rect width='100%' height='100%' fill='red'/></svg>")).unwrap();
            assert_eq!(dimensions(&input).await.unwrap(), expected);
            let output = workspace.path().join(format!("render-{index}.png"));
            render(
                &input,
                &output,
                &Resize {
                    mode: ResizeMode::None,
                    svg_scale: 1,
                    ..Resize::default()
                },
            )
            .await
            .unwrap();
            assert_eq!(crate::pipeline::probe_dims(&output).await, Some(expected));
        }
        let broken = workspace.path().join("broken.svg");
        for source in [
            "<svg xmlns='http://www.w3.org/2000/svg'>",
            "<svg xmlns='http://www.w3.org/2000/svg' width='0' height='0'/>",
        ] {
            std::fs::write(&broken, source).unwrap();
            assert!(dimensions(&broken).await.is_err(), "{source}");
        }
    }
}
