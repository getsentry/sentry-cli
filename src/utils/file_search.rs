use std::collections::BTreeSet;
use std::fs;
use std::io::Read as _;
use std::path::PathBuf;

use anyhow::Result;
use console::style;
use ignore::overrides::OverrideBuilder;
use ignore::types::TypesBuilder;
use ignore::WalkBuilder;
use log::{info, warn};

use crate::utils::progress::{ProgressBar, ProgressStyle};

use super::fs::{decompress_gzip_content, is_gzip_compressed};

pub struct ReleaseFileSearch {
    path: PathBuf,
    extensions: BTreeSet<String>,
    ignores: BTreeSet<String>,
    ignore_file: Option<String>,
    decompress: bool,
    respect_ignores: bool,
    sort_entries: bool,
}

#[derive(Eq, PartialEq, Hash)]
pub struct ReleaseFileMatch {
    pub base_path: PathBuf,
    pub path: PathBuf,
    pub contents: Vec<u8>,
}

impl ReleaseFileSearch {
    pub fn new(path: PathBuf) -> Self {
        ReleaseFileSearch {
            path,
            extensions: BTreeSet::new(),
            ignore_file: None,
            ignores: BTreeSet::new(),
            decompress: false,
            respect_ignores: false,
            sort_entries: false,
        }
    }

    pub fn decompress(&mut self, decompress: bool) -> &mut Self {
        self.decompress = decompress;
        self
    }

    pub fn extensions<E>(&mut self, extensions: E) -> &mut Self
    where
        E: IntoIterator,
        E::Item: Into<String>,
    {
        for extension in extensions {
            self.extensions.insert(extension.into());
        }
        self
    }

    pub fn ignores<I>(&mut self, ignores: I) -> &mut Self
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        for ignore in ignores {
            self.ignores.insert(ignore.into());
        }
        self
    }

    pub fn ignore_file<P>(&mut self, path: P) -> &mut Self
    where
        P: Into<String>,
    {
        let path = path.into();
        if !path.is_empty() {
            self.ignore_file = Some(path);
        }
        self
    }

    pub fn respect_ignores(&mut self, respect: bool) -> &mut Self {
        self.respect_ignores = respect;
        self
    }

    /// When enabled, directory entries are yielded in sorted order, making
    /// the walk deterministic across filesystems. Opt-in because callers that
    /// don't care about order pay no sort cost.
    pub fn sort_entries(&mut self, sort: bool) -> &mut Self {
        self.sort_entries = sort;
        self
    }

    pub fn collect_file(path: PathBuf) -> Result<ReleaseFileMatch> {
        // NOTE: `collect_file` currently do not handle gzip decompression,
        // as its mostly used for 3rd tools like xcode or gradle.
        let mut f = fs::File::open(path.clone())?;
        let mut contents = Vec::new();
        f.read_to_end(&mut contents)?;

        Ok(ReleaseFileMatch {
            base_path: path.clone(),
            path,
            contents,
        })
    }

    pub fn collect_files(&self) -> Result<Vec<ReleaseFileMatch>> {
        let progress_style = ProgressStyle::default_spinner().template(
            "{spinner} Searching for files...\
        \n  found {prefix:.yellow} {msg:.dim}",
        );

        let pb = ProgressBar::new_spinner();
        pb.enable_steady_tick(100);
        pb.set_style(progress_style);

        let mut collected = Vec::new();

        let mut builder = WalkBuilder::new(&self.path);
        builder.follow_links(true);

        if self.sort_entries {
            builder.sort_by_file_name(|a, b| a.cmp(b));
        }

        if !self.respect_ignores {
            builder.git_exclude(false).git_ignore(false).ignore(false);
        } else {
            // The searched directory is given explicitly, so ignore rules from
            // outside it must not filter out its contents: a parent `.gitignore`
            // pattern such as `**/build/**` would otherwise empty a bundle whose
            // input directory lives under `build/` (the Gradle plugin passes
            // exactly such a directory). Ignore files inside the searched
            // directory are still respected.
            builder.parents(false).git_global(false);
        }

        if !&self.extensions.is_empty() {
            let mut types_builder = TypesBuilder::new();
            for ext in &self.extensions {
                let ext_name = ext.replace('.', "");
                types_builder.add(&ext_name, &format!("*.{ext}"))?;
            }
            builder.types(types_builder.select("all").build()?);
        }

        if let Some(ignore_file) = &self.ignore_file {
            // This could yield an optional partial error
            // We ignore this error to match behavior of git
            builder.add_ignore(ignore_file);
        }

        if !&self.ignores.is_empty() {
            let mut override_builder = OverrideBuilder::new(&self.path);
            for ignore in &self.ignores {
                override_builder.add(ignore)?;
            }
            builder.overrides(override_builder.build()?);
        }

        for result in builder.build() {
            let file = result?;
            if file.file_type().is_some_and(|t| t.is_dir()) {
                continue;
            }
            pb.set_message(format!("{}", file.path().display()));

            info!("found: {} ({} bytes)", file.path().display(), {
                #[expect(clippy::unwrap_used, reason = "legacy code")]
                file.metadata().unwrap().len()
            });

            let mut f = fs::File::open(file.path())?;
            let mut contents = Vec::new();
            f.read_to_end(&mut contents)?;

            if self.decompress && is_gzip_compressed(&contents) {
                contents = decompress_gzip_content(&contents).unwrap_or_else(|_| {
                    warn!("Could not decompress: {}", file.path().display());
                    contents
                });
            }

            let file_match = ReleaseFileMatch {
                base_path: self.path.clone(),
                path: file.path().to_path_buf(),
                contents,
            };
            collected.push(file_match);

            pb.set_prefix(collected.len().to_string());
        }

        pb.finish_and_clear();
        println!(
            "{} Found {} {}",
            style(">").dim(),
            style(collected.len()).yellow(),
            match collected.len() {
                1 => "file",
                _ => "files",
            }
        );

        Ok(collected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &std::path::Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn parent_gitignore_does_not_filter_explicit_directory() {
        let root = tempfile::tempdir().unwrap();
        // A git repo whose .gitignore matches files under any build/ directory,
        // with the explicitly searched directory inside build/ (the layout the
        // Sentry Gradle plugin produces).
        fs::create_dir_all(root.path().join(".git")).unwrap();
        write(&root.path().join(".gitignore"), "**/build/**\n");
        let input = root
            .path()
            .join("app/build/intermediates/sentry/java/source-to-bundle");
        write(
            &input.join("com/example/Foo.java"),
            "package com.example;\npublic class Foo {}\n",
        );

        let files = ReleaseFileSearch::new(input)
            .extensions(["java"])
            .respect_ignores(true)
            .collect_files()
            .unwrap();

        assert_eq!(files.len(), 1);
        assert!(files[0].path.ends_with("com/example/Foo.java"));
    }

    #[test]
    fn gitignore_inside_searched_directory_is_still_respected() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(".git")).unwrap();
        write(&root.path().join("src/.gitignore"), "Generated.java\n");
        write(
            &root.path().join("src/com/example/Foo.java"),
            "class Foo {}\n",
        );
        write(
            &root.path().join("src/com/example/Generated.java"),
            "class Generated {}\n",
        );

        let files = ReleaseFileSearch::new(root.path().join("src"))
            .extensions(["java"])
            .respect_ignores(true)
            .collect_files()
            .unwrap();

        assert_eq!(files.len(), 1);
        assert!(files[0].path.ends_with("com/example/Foo.java"));
    }
}
