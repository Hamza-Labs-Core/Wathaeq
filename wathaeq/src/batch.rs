// SPDX-License-Identifier: MPL-2.0
use std::path::PathBuf;
use wathaeq_core::batch::Workflow;

pub(super) fn run(args: &[String]) -> Result<(), String> {
    let usage = concat!(
        "batch (--steps 'watermark Draft; number' | --workflow file) ",
        "[--save new-file] [-o directory PDF-or-folder ...] [--lang=ar]"
    );
    let mut source = None;
    let mut save = None;
    let mut out = None;
    let mut inputs = Vec::new();
    let mut rtl = false;
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--steps" if source.is_none() => source = Some(iter.next().ok_or(usage)?.clone()),
            "--workflow" if source.is_none() => {
                source = Some(
                    Workflow::load(std::path::Path::new(iter.next().ok_or(usage)?))
                        .map_err(|e| e.to_string())?,
                )
            }
            "--save" if save.is_none() => save = Some(PathBuf::from(iter.next().ok_or(usage)?)),
            "-o" | "--output" if out.is_none() => {
                out = Some(PathBuf::from(iter.next().ok_or(usage)?))
            }
            "--lang=ar" => rtl = true,
            "--lang=en" => rtl = false,
            "--" => {
                inputs.extend(iter.map(PathBuf::from));
                break;
            }
            s if !s.starts_with('-') => inputs.push(PathBuf::from(s)),
            _ => return Err(usage.into()),
        }
    }
    let workflow = Workflow::parse(&source.ok_or(usage)?).map_err(|e| e.to_string())?;
    if inputs.is_empty() != out.is_none() || inputs.is_empty() && save.is_none() {
        return Err(usage.into());
    }
    let install = super::default_managed_install_dir();
    for path in out.iter().chain(save.iter()) {
        if install
            .as_ref()
            .is_some_and(|d| super::is_path_inside_dir(path, d))
        {
            return Err(
                "Choose a folder outside the installation / اختر مجلداً خارج مجلد التطبيق".into(),
            );
        }
    }
    if let Some(path) = save {
        workflow.save_new(&path).map_err(|e| e.to_string())?
    }
    let Some(out) = out else { return Ok(()) };
    let secret = if workflow.needs_password() {
        std::env::var("WATHAEQ_BATCH_PASSWORD")
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or("Set WATHAEQ_BATCH_PASSWORD / عيّن كلمة مرور التشغيل")?
    } else {
        String::new()
    };
    let results = workflow.run(&inputs, &out, &secret, rtl);
    if results.is_empty() {
        return Err("No PDFs found / لا توجد ملفات PDF".into());
    }
    let mut failed = 0;
    for file in results {
        match file.result {
            Ok(path) => println!("{} → {}", file.input.display(), path.display()),
            Err(reason) => {
                failed += 1;
                eprintln!("{} — {reason}", file.input.display())
            }
        }
    }
    if failed == 0 {
        Ok(())
    } else {
        Err(format!("Failed / تعذّر إكمال {failed}"))
    }
}

#[cfg(test)]
mod tests {
    use super::run;
    use std::fs;

    #[test]
    fn save_load_and_run_through_the_cli_after_a_bad_input() {
        use wathaeq_core::{create, Limits, PageSize};
        let dir = std::env::temp_dir().join(format!(
            "wathaeq-batch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let bytes = create::blank(1, PageSize::Letter, Limits::attachment()).unwrap();
        fs::write(path("original.pdf"), &bytes).unwrap();
        run(&[
            "--steps".into(),
            "rotate 90".into(),
            "--save".into(),
            path("rotate.txt"),
        ])
        .unwrap();
        let args = [
            "--workflow".into(),
            path("rotate.txt"),
            "-o".into(),
            path("out"),
            path("absent.pdf"),
            path("original.pdf"),
        ];
        assert!(run(&args).is_err());
        assert!(dir.join("out/original-copy.pdf").is_file());
        assert_eq!(fs::read(path("original.pdf")).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }
}
