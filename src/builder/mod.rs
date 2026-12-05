pub mod actor;
pub mod config;
pub mod event;

use super::util::*;
use crate::{
    builder::{actor::Actor, event::Event},
    unzip_some::unzip_some,
};
use anyhow::{Context, Result, anyhow, format_err};
use botw_utils::{get_canon_name, get_canon_name_without_root, hashes::StockHashTable};
use colored::*;
use fs_err as fs;
use join_str::jstr;
use path_slash::{PathBufExt, PathExt};
use rayon::prelude::*;
use roead::{
    Endian,
    byml::{Byml, Map},
    sarc::{Sarc, SarcWriter},
    yaz0::{compress, decompress},
};
use rstb::ResourceSizeTable;
use rustc_hash::{FxBuildHasher, FxHashMap as HashMap};
use scc::{HashMap as SyncMap, HashSet};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub type Hash = BTreeMap<String, Byml>;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BuildConfig {
    pub meta: HashMap<String, String>,
    pub flags: Vec<String>,
    pub options: HashMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WarnLevel {
    None,
    Warn,
    Error,
}

#[derive(Debug)]
pub struct Builder {
    pub be: bool,
    pub source: PathBuf,
    pub output: PathBuf,
    pub content: PathBuf,
    pub aoc: PathBuf,
    pub file_times: HashMap<PathBuf, u64>,
    pub modified_files: HashSet<PathBuf, FxBuildHasher>,
    pub sorted_modified: std::sync::OnceLock<Vec<PathBuf>>,
    pub hash_table: StockHashTable,
    pub compiled: SyncMap<PathBuf, Vec<u8>, FxBuildHasher>,
    pub size_table: Arc<Mutex<ResourceSizeTable>>,
    pub title_actors: HashSet<String, FxBuildHasher>,
    pub title_events: HashSet<String, FxBuildHasher>,
    pub actorinfo: Option<Hash>,
    pub meta: HashMap<String, String>,
    pub warn: WarnLevel,
    pub verbose: bool,
}

impl Builder {
    #[inline]
    fn endian(&self) -> Endian {
        if self.be { Endian::Big } else { Endian::Little }
    }

    #[inline]
    fn rstb_endian(&self) -> rstb::Endian {
        if self.be {
            rstb::Endian::Big
        } else {
            rstb::Endian::Little
        }
    }

    #[inline]
    fn vprint(&self, message: &str) {
        if self.verbose {
            println!("{}", message.bright_black());
        }
    }

    fn warn(&self, message: &str) -> Result<()> {
        match self.warn {
            WarnLevel::None => Ok(()),
            WarnLevel::Warn => {
                println!("{}", message.yellow());
                Ok(())
            }
            WarnLevel::Error => Err(format_err!("{}", message.red())),
        }
    }

    #[inline(always)]
    fn source_content(&self) -> PathBuf {
        self.source.join(&self.content)
    }

    #[inline(always)]
    fn out_content(&self) -> PathBuf {
        self.output.join(&self.content)
    }

    fn get_canon_name(&self, file: &Path) -> Option<String> {
        if let Some(sarc_root) = file
            .ancestors()
            .skip(1)
            .find(|p| SARC_EXTS.contains(&p.extension()))
        {
            get_canon_name_without_root(file.strip_prefix(sarc_root).unwrap())
                .map(|canon| canon.into_string())
        } else if let Ok(source_rel) = file.strip_prefix(&self.source) {
            get_canon_name(source_rel).map(|canon| canon.into_string())
        } else if let Ok(out_rel) = file.strip_prefix(&self.output) {
            get_canon_name(out_rel).map(|canon| canon.into_string())
        } else {
            unreachable!()
        }
    }

    /// Extension used for RSTB/compression decisions: the real extension, or
    /// for `.yml` sources the extension hidden in the file stem (`foo.sbxml.yml`
    /// -> `sbxml`).
    fn resource_ext(file: &Path) -> Result<&str> {
        let ext = get_ext(file)?;
        if ext == "yml" {
            Ok(file
                .file_stem()
                .and_then(|s| s.to_str())
                .context("Uh oh")?
                .rsplit('.')
                .next()
                .context("Uh oh")?)
        } else {
            Ok(ext)
        }
    }

    /// Read and convert a source file to its binary form, **without** Yaz0
    /// compression, and register it in the RSTB from that uncompressed form.
    fn get_resource_data_raw(&self, file: &Path) -> Result<Vec<u8>> {
        let bytes = std::fs::read(file)
            .with_context(|| jstr!("Failed to read {file.to_str().unwrap()}"))?;
        let ext = get_ext(file)?;
        let data = if ext == "yml" {
            let text = std::str::from_utf8(&bytes)?;
            if text.len() >= 3 && &text[0..3] == "!io" {
                parse_aamp_text(text)
                    .with_context(|| jstr!("Failed to parse AAMP file {file.to_str().unwrap()}"))?
                    .to_binary()
            } else {
                parse_byml(text)
                    .with_context(|| jstr!("Failed to parse BYML file {file.to_str().unwrap()}"))?
                    .to_binary(self.endian())
            }
        } else {
            bytes
        };
        let ext = Self::resource_ext(file)?;
        if !EXCLUDE_RSTB.contains(&ext) {
            let canon = self.get_canon_name(Path::new(
                file.to_str()
                    .context("Funky filename")?
                    .trim_end_matches(".yml"),
            ));
            if let Some(canon) = canon {
                // Some source files are already Yaz0-compressed. Decompress
                // those once with roead and hash/estimate from the
                // decompressed bytes: XXH64(decompressed) is exactly
                // botw_utils::yaz0::hash(compressed), and rstb's estimator
                // would have decompressed to the very same bytes itself.
                let decompressed;
                let hash_data: &[u8] = if data.starts_with(b"Yaz0") {
                    decompressed = decompress(&data)?;
                    &decompressed
                } else {
                    &data
                };
                if self.hash_table.is_file_modded(&canon, hash_data, true) {
                    let size = rstb::calc::estimate_from_slice_and_name(
                        hash_data,
                        &canon,
                        self.rstb_endian(),
                    );
                    let mut size_table = self.size_table.lock().unwrap();
                    match size {
                        Some(size) => {
                            if size > size_table.get(canon.as_str()).unwrap_or(0) {
                                size_table.set(canon.as_str(), size)?;
                            }
                        }
                        None => {
                            size_table.remove(canon.as_str());
                        }
                    }
                }
            }
        };
        Ok(data)
    }

    fn get_resource_data(&self, file: &Path) -> Result<Vec<u8>> {
        if let Some(data) = self.compiled.get(file) {
            return Ok(data.clone());
        }
        let data = self.get_resource_data_raw(file)?;
        let ext = Self::resource_ext(file)?;
        let data = if !data.starts_with(b"Yaz0") && ext.starts_with('s') && ext != "sarc" {
            compress(data)
        } else {
            data
        };
        Ok(data)
    }

    fn modified_under(&self, root: &Path) -> Vec<PathBuf> {
        // Modified files sorted by components: every path under `root` forms a
        // contiguous block starting at the first path >= root, so each call is
        // O(log n + block) instead of scanning the whole set.
        let sorted = self.sorted_modified.get_or_init(|| {
            let mut v: Vec<PathBuf> = Vec::new();
            self.modified_files.scan(|f| v.push(f.clone()));
            v.sort_unstable();
            v
        });
        let start = sorted.partition_point(|p| p.as_path() < root);
        sorted[start..]
            .iter()
            .take_while(|p| p.starts_with(root))
            .cloned()
            .collect()
    }

    fn set_resource_size(&self, entry: &str, data: &[u8]) -> Result<()> {
        // Entries stored Yaz0-compressed are hashed/estimated from their
        // decompressed form: XXH64(decompressed) == botw_utils::yaz0::hash,
        // and rstb's estimator would decompress internally anyway. Decompress
        // once here with roead instead of twice, byte-by-byte.
        let decompressed;
        let hash_data: &[u8] = if data.starts_with(b"Yaz0") {
            decompressed = decompress(data)?;
            &decompressed
        } else {
            data
        };
        if !self.hash_table.is_file_modded(entry, hash_data, true) {
            return Ok(());
        }
        // Estimate before taking the lock so Rayon workers don't queue behind
        // the size table while hashing/parsing.
        let size = rstb::calc::estimate_from_slice_and_name(hash_data, entry, self.rstb_endian());
        let mut size_table = self.size_table.lock().unwrap();
        match size {
            Some(size) => {
                if size > size_table.get(entry).unwrap_or(0) {
                    size_table.set(entry, size)?;
                }
            }
            None => {
                size_table.remove(entry);
            }
        }
        Ok(())
    }

    fn load_modified_files(&mut self) -> Result<()> {
        println!("Scanning project files");
        let db = self.source.join(".db");
        if db.exists() && fs::metadata(&db)?.len() > 1 {
            self.file_times.extend(
                fs::read_to_string(db)?
                    .lines()
                    .filter(|x| !x.is_empty())
                    .map(|l| -> Result<(PathBuf, u64)> {
                        let mut data = l.split(',');
                        Ok((
                            self.source.join(data.next().context("Invalid DB")?),
                            str::parse::<u64>(data.next().context("Invalid DB")?)?,
                        ))
                    })
                    .collect::<Result<Vec<(PathBuf, u64)>>>()?,
            );
        }
        self.modified_files = {
            let files = HashSet::default();
            for file in glob::glob(self.source.join("**/*").to_str().context("Bad glob")?)?
                .filter_map(Result::ok)
                .filter(|f| f.is_file() && f.file_name() != Some(OsStr::new(".db")))
                .filter(|file| {
                    if !self.file_times.contains_key(file) {
                        return true;
                    }
                    let recorded = self.file_times[file];
                    fs::metadata(file)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|modified| {
                            std::time::UNIX_EPOCH
                                .checked_add(std::time::Duration::from_secs(recorded))
                                .map(|base| modified.duration_since(base).is_ok())
                        })
                        .unwrap_or(true)
                })
            {
                let _ = files.insert(file);
            }
            files
        };
        Ok(())
    }

    fn load_actorinfo(&mut self) -> Result<()> {
        println!("Loading actor info");
        self.actorinfo = Some(
            glob::glob(
                self.source_content()
                    .join("Actor/ActorInfo/**/*.info.yml")
                    .as_os_str()
                    .to_str()
                    .unwrap(),
            )?
            .filter_map(Result::ok)
            .try_fold(BTreeMap::new(), |mut actorinfo, file| -> Result<Hash> {
                actorinfo.insert(
                    file.file_stem()
                        .context("Whoa, no filename")?
                        .to_string_lossy()
                        .trim_end_matches(".info")
                        .into(),
                    parse_byml(&fs::read_to_string(&file)?).with_context(|| {
                        format!("Failed to parse actor info {}", file.display())
                    })?,
                );
                Ok(actorinfo)
            })?,
        );
        Ok(())
    }

    // TODO: Make use of these
    // fn update_actorinfo(&mut self, info: Hash) -> Result<()> {
    //     if let Some(actorinfo) = self.actorinfo.as_mut() {
    //         actorinfo.extend(info);
    //     } else {
    //         let actorinfo_path = self.source_content().join("Actor/ActorInfo");
    //         if actorinfo_path.exists() {
    //             self.load_actorinfo()?;
    //             self.actorinfo.as_mut().unwrap().extend(info);
    //         } else {
    //             self.warn("Actor info should be updated, but Actor/ActorInfo is missing")?;
    //         }
    //     }
    //     Ok(())
    // }

    fn build_actors(&mut self) -> Result<()> {
        let actor_root = self.source_content().join("Actor");
        if self.modified_files.any(|p| p.starts_with(&actor_root)) {
            println!("Checking actor packs");
            let modded_actors: Vec<Actor> =
                glob::glob(actor_root.join("ActorLink/*.bxml.yml").to_str().unwrap())?
                    .filter_map(Result::ok)
                    .collect::<Vec<_>>()
                    .into_par_iter()
                    .map(|f| Actor::new(self, &f))
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .flatten()
                    .collect();
            if !modded_actors.is_empty() {
                let output_pack_dir = self.out_content().join("Actor/Pack");
                std::fs::create_dir_all(&output_pack_dir)?;
                println!("Building {} actor packs", modded_actors.len());
                let (title_actors, free_actors): (Vec<_>, Vec<_>) = modded_actors
                    .into_par_iter()
                    .partition(|a| self.title_actors.contains(&a.name));
                self.vprint(&format!("  {} normal actor packs", free_actors.len()));
                free_actors
                    .into_par_iter()
                    .try_for_each(|a| -> Result<()> {
                        std::fs::write(
                            output_pack_dir.join(jstr!("{&a.name}.sbactorpack")),
                            a.build()?,
                        )?;
                        Ok(())
                    })?;
                self.vprint(&format!("  {} TitleBG actor packs", title_actors.len()));
                let built_title_actors = title_actors
                    .into_par_iter()
                    .map(|a| -> Result<(PathBuf, Vec<u8>)> {
                        Ok((
                            jstr!("TitleBG.pack/Actor/Pack/{&a.name}.sbactorpack").into(),
                            a.build()?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                for (path, data) in built_title_actors {
                    let _ = self.compiled.insert(path, data);
                }
            }
        }
        Ok(())
    }

    fn build_actorinfo(&mut self) -> Result<()> {
        if let Some(actorinfo) = self.actorinfo.take() {
            println!("Building actor info");
            let mut info = roead::byml::Map::default();
            info.insert(
                "Hashes".into(),
                Byml::Array({
                    let mut hashes: Vec<_> = actorinfo.keys().map(|n| hash_name(n)).collect();
                    hashes.sort_unstable();
                    hashes
                        .into_par_iter()
                        .map(|hash| {
                            if hash < 2147483648 {
                                Byml::I32(hash as i32)
                            } else {
                                Byml::U32(hash)
                            }
                        })
                        .collect()
                }),
            );
            info.insert(
                "Actors".into(),
                Byml::Array({
                    let mut actors: Vec<_> = actorinfo.into_par_iter().map(|(_, a)| a).collect();
                    actors.sort_unstable_by_key(|a| {
                        hash_name(a.as_map().unwrap()["name"].as_string().unwrap())
                    });
                    actors
                }),
            );
            let actor_info_out = self.out_content().join("Actor/ActorInfo.product.sbyml");
            fs::create_dir_all(actor_info_out.parent().context("No parent???")?)?;
            fs::write(
                actor_info_out,
                compress(Byml::Map(info).to_binary(self.endian())),
            )?;
        }
        Ok(())
    }

    fn build_events(&mut self) -> Result<()> {
        let event_root = self.source_content().join("Event");
        let event_info_root = event_root.join("EventInfo");
        if event_root.exists() {
            println!("Checking events");
            let title_event_path = self.source_content().join("Pack/TitleBG.pack/EventFlow");
            if title_event_path.exists() {
                for file in glob::glob(title_event_path.join("*.bfevfl").to_str().unwrap())?
                    .flat_map(Result::ok)
                    .map(|f| f.file_stem().unwrap().to_string_lossy().into())
                {
                    let _ = self.title_events.insert(file);
                }
            };
            let (event_info, event_packs): (Map, Vec<Event>) = unzip_some(
                glob::glob(event_info_root.join("*.info.yml").to_str().unwrap())?
                    .filter_map(Result::ok)
                    .collect::<Vec<_>>()
                    .into_par_iter()
                    .map(|file| -> Result<(Map, Option<Event>)> { Event::new(self, &file) })
                    .collect::<Result<Vec<_>>>()?
                    .into_par_iter()
                    .map(|(i, e)| (Some(i), e)),
            );
            if self.modified_files.any(|p| p.starts_with(&event_info_root)) {
                println!("Building event info");
                let data = Byml::Map(event_info).to_binary(self.endian());
                self.set_resource_size("Event/EventInfo.product.byml", &data)?;
                let _ = self
                    .compiled
                    .insert("Event/EventInfo.product.sbyml".into(), compress(data));
            }
            if !event_packs.is_empty() {
                let output_pack_dir = self.out_content().join("Event");
                std::fs::create_dir_all(&output_pack_dir)?;
                println!("Building {} event packs", event_packs.len());
                event_packs
                    .into_par_iter()
                    .try_for_each(|e| -> Result<()> {
                        std::fs::write(
                            output_pack_dir.join(jstr!("{&e.name}.sbeventpack")),
                            e.build()?,
                        )?;
                        Ok(())
                    })?;
            }
        }
        Ok(())
    }

    fn build_texts(&self) -> Result<()> {
        let message_root = self.source_content().join("Message");
        if !message_root.exists() {
            return Ok(());
        }
        let pack_out = self.out_content().join("Pack");
        fs::create_dir_all(&pack_out)?;
        for dir in fs::read_dir(&message_root)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|e| e.is_dir())
        {
            if !self.modified_files.any(|f| f.starts_with(&dir)) {
                continue;
            }
            let lang = dir
                .file_name()
                .context("Weird")?
                .to_str()
                .context("Weird")?;
            println!("Building {} texts", lang);
            let endian = if self.be {
                msyt::Endianness::Big
            } else {
                msyt::Endianness::Little
            };
            let entries = glob::glob(dir.join("**/*.msyt").to_str().unwrap())?
                .filter_map(Result::ok)
                .collect::<Vec<_>>()
                .into_par_iter()
                .map(|f| -> Result<(String, Vec<u8>)> {
                    let text = fs::read_to_string(&f)?;
                    let msyt = parse_msyt(&text).with_context(|| f.to_slash_lossy().to_string())?;
                    Ok((
                        f.strip_prefix(&dir)?
                            .with_extension("msbt")
                            .to_slash_lossy()
                            .into_owned(),
                        msyt.into_msbt_bytes(endian)
                            .with_context(|| f.to_slash_lossy().to_string())?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            let mut message_sarc = SarcWriter::new(self.endian());
            for (name, data) in entries {
                message_sarc.add_file(name, data);
            }
            let message_bytes = message_sarc.to_binary();
            let message_path = jstr!("Message/Msg_{lang}.product.ssarc");
            self.set_resource_size(&message_path.replace(".ss", ".s"), &message_bytes)?;
            let mut bootup_sarc = SarcWriter::new(self.endian());
            bootup_sarc.add_file(&message_path, compress(message_bytes));
            fs::write(
                pack_out.join(jstr!("Bootup_{lang}.pack")),
                bootup_sarc.to_binary(),
            )?;
        }
        Ok(())
    }

    fn build_sarc(&self, sarc_path: &Path, sarc: &mut SarcWriter) -> Result<Vec<u8>> {
        let prefix = if sarc_path.join(".slash").exists() {
            "/"
        } else {
            ""
        };
        let align_path = sarc_path.join(".align");
        if align_path.exists() {
            sarc.set_min_alignment(fs::read_to_string(align_path)?.parse::<u8>()?.into());
        }
        if sarc_path.file_name() == Some(std::ffi::OsStr::new("TitleBG.pack")) {
            self.compiled.scan(|path, data| {
                if let Ok(path) = path.strip_prefix("TitleBG.pack") {
                    sarc.add_file(path.to_str().unwrap(), data.clone());
                }
            });
        } else if sarc_path.file_name() == Some(std::ffi::OsStr::new("Bootup.pack")) {
            if let Ok(data) = self.get_resource_data(Path::new("Event/EventInfo.product.sbyml")) {
                sarc.add_file("Event/EventInfo.product.sbyml", data);
            } else if sarc.get_file("Event/EventInfo.product.sbyml").is_none() {
                anyhow::bail!("No event info???")
            }
        };
        let mut files: Vec<PathBuf> = self
            .modified_under(sarc_path)
            .into_iter()
            .filter(|f| {
                if let Ok(file) = f.strip_prefix(sarc_path) {
                    file.ancestors()
                        .skip(1)
                        .all(|s| !SARC_EXTS.contains(&s.extension()))
                        && !file
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n.starts_with('.'))
                            .unwrap_or(true)
                } else {
                    false
                }
            })
            .collect();
        files.extend(
            glob::glob(&sarc_path.join("**/*.*").to_string_lossy())?
                .filter_map(Result::ok)
                .filter(|f| f.is_dir()),
        );
        // Snapshot existing nested archives before the parallel phase:
        // SarcWriter::get_file needs `&mut self`, so it can't be called from a
        // Rayon worker while the archive is shared.
        let mut existing: HashMap<String, Vec<u8>> = HashMap::default();
        for f in &files {
            if f.is_dir() && SARC_EXTS.contains(&f.extension()) {
                if let Ok(rel) = f.strip_prefix(&sarc_path) {
                    let add_path =
                        jstr!(r#"{prefix}{&rel.to_slash_lossy().trim_end_matches(".yml")}"#);
                    if let Some(data) = sarc.get_file(&*add_path) {
                        existing.insert(add_path, data.clone());
                    }
                }
            }
        }
        // Convert/compress every member in parallel, then insert into the
        // archive serially (SarcWriter is not Sync). Rayon's `collect` keeps
        // the original order, so the archive bytes are unchanged.
        let entries = {
            let existing = &existing;
            files
                .into_par_iter()
                .map(|f| -> Result<Option<(String, Vec<u8>)>> {
                    let add_path = jstr!(r#"{prefix}{&f.strip_prefix(&sarc_path)?.to_slash_lossy().trim_end_matches(".yml")}"#);
                    if f.is_dir() && SARC_EXTS.contains(&f.extension()) {
                        let mut sarc_writer = if let Some(data) = existing.get(&add_path) {
                            SarcWriter::from_sarc(&Sarc::new(
                                data
                            )?)
                        } else {
                            SarcWriter::new(self.endian())
                        };
                        let data = self.build_sarc(&f, &mut sarc_writer)?;
                        if let Some(canon) = botw_utils::get_canon_name_without_root(&add_path) {
                            self.set_resource_size(canon.as_str(), &data)?;
                        }
                        Ok(Some((add_path, data)))
                    } else if f.is_file() {
                        // Register in the RSTB from the *uncompressed* form:
                        // identical result to hashing the Yaz0 bytes, but
                        // without decompressing the file twice (once in
                        // botw_utils::yaz0::hash, once inside rstb's estimator).
                        let raw = self.get_resource_data_raw(&f)?;
                        if let Some(canon) = botw_utils::get_canon_name_without_root(&add_path) {
                            self.set_resource_size(canon.as_str(), &raw)?;
                        }
                        Ok(Some((add_path, raw)))
                    } else {
                        Ok(None)
                    }
                })
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        };
        for (add_path, data) in entries {
            let ext = add_path.rfind('.').map(|i| &add_path[i + 1..]);
            sarc.add_file(
                &add_path,
                if !data.starts_with(b"Yaz0")
                    && ext.map(|e| e.starts_with('s')).unwrap_or(false)
                    && ext != Some("sarc")
                {
                    compress(data)
                } else {
                    data
                },
            );
        }
        if !sarc.files.is_empty() {
            Ok(sarc.to_binary())
        } else {
            Ok(vec![])
        }
    }

    fn build_packs(&self) -> Result<()> {
        for root in [&self.aoc, &self.content] {
            let source_root = self.source.join(root);
            let modified = self.modified_under(&source_root);
            let packs = glob::glob(&source_root.join("Pack/*.pack").to_string_lossy())?
                .filter_map(Result::ok)
                .filter(|f| {
                    SARC_EXTS.contains(&f.extension())
                        && modified.iter().any(|mf| mf.starts_with(f))
                })
                .collect::<Vec<_>>();
            println!("Building {} packs", packs.len());
            packs.into_par_iter().try_for_each(|pack| -> Result<()> {
                self.vprint(&format!(
                    "Building {}",
                    pack.file_name()
                        .and_then(|n| n.to_str())
                        .context("No pack name")?
                ));
                let out = self
                    .output
                    .join(root)
                    .join(pack.strip_prefix(&source_root)?);
                let mut sarc = if out.exists() {
                    SarcWriter::from_sarc(&Sarc::new(fs::read(&out)?)?)
                } else {
                    SarcWriter::new(self.endian())
                };
                fs::create_dir_all(out.parent().context("No parent???")?)?;
                fs::write(out, self.build_sarc(&pack, &mut sarc)?)?;
                Ok(())
            })?;
        }
        Ok(())
    }

    fn build_maps(&self) -> Result<()> {
        for root in [&self.aoc, &self.content] {
            let map_dir = self.source.join(root).join("Map");
            if self.modified_files.any(|f| f.starts_with(&map_dir)) {
                println!(
                    "Building {} maps",
                    if root == &self.aoc { "DLC" } else { "base" }
                );
                let yml_ext = Some(OsStr::new("yml"));
                let files = self.modified_under(&map_dir);
                files.into_par_iter().try_for_each(|f| -> Result<()> {
                    let out = self
                        .output
                        .join(root)
                        .join("Map")
                        .join(f.strip_prefix(&map_dir)?);
                    fs::create_dir_all(out.parent().context("No parent??")?)?;
                    fs::write(
                        if out.extension() == yml_ext {
                            out.with_extension("")
                        } else {
                            out
                        },
                        self.get_resource_data(&f)?,
                    )?;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    fn build_misc(&self) -> Result<()> {
        let phys_root = self.source_content().join("Physics");
        let (phys_hksc, phys_tmrb) = (
            phys_root.join("StaticCompound"),
            phys_root.join("TeraMeshRigidBody"),
        );
        let all_modified = self.modified_under(&self.source);
        let misc_files: Vec<PathBuf> = [&self.aoc, &self.content]
            .into_iter()
            .flat_map(|r| {
                UNPROCESSED_DIRS
                    .iter()
                    .map(|d| self.source.join(r).join(d))
                    .collect::<Vec<PathBuf>>()
            })
            .flat_map(|s| {
                all_modified
                    .iter()
                    .filter(|f| f.starts_with(&s))
                    .cloned()
                    .collect::<Vec<PathBuf>>()
            })
            .filter(|f| {
                !f.starts_with(&phys_root)
                    || (f.starts_with(&phys_hksc) || f.starts_with(&phys_tmrb))
            })
            .collect();
        if !misc_files.is_empty() {
            println!("Building {} miscellaneous files", misc_files.len());
            misc_files.into_par_iter().try_for_each(|f| -> Result<()> {
                let out = self.output.join(f.strip_prefix(&self.source)?);
                fs::create_dir_all(out.parent().context("No parent???")?)?;
                if let Some(canon) = self.get_canon_name(&f) {
                    let data = fs::read(f)?;
                    self.set_resource_size(&canon, &data)?;
                    fs::write(&out, data)?;
                } else {
                    fs::copy(f, &out)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn build_rstb(&self) -> Result<()> {
        println!("Building RSTB");
        let res_dir = self.output.join(&self.content).join("System/Resource");
        fs::create_dir_all(&res_dir)?;
        fs::write(
            res_dir.join("ResourceSizeTable.product.srsizetable"),
            compress(self.size_table.lock().unwrap().to_binary(if self.be {
                rstb::Endian::Big
            } else {
                rstb::Endian::Little
            })?),
        )?;
        Ok(())
    }

    fn update_db(&mut self) -> Result<()> {
        println!("Saving state");
        let moment = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        self.modified_files.scan(|f| {
            self.file_times.insert(f.clone(), moment);
        });
        let mut db = std::fs::File::create(self.source.join(".db"))?;
        for (f, t) in &self.file_times {
            writeln!(
                db,
                "{},{}",
                f.strip_prefix(&self.source)?.to_slash_lossy(),
                t
            )?;
        }
        Ok(())
    }

    fn build_meta(&self) -> Result<()> {
        if self.be {
            let mut file = fs::File::create(self.output.join("rules.txt"))?;
            writeln!(file, "[Definition]")?;
            writeln!(
                file,
                "titleIds = 00050000101C9300,00050000101C9400,00050000101C9500"
            )?;
            if !self.meta.contains_key("path") && self.meta.contains_key("name") {
                writeln!(
                    file,
                    "path = The Legend of Zelda: Breath of the Wild/Mods/{}",
                    self.meta["name"]
                )?;
            }
            for (k, v) in self.meta.iter() {
                writeln!(file, "{} = {}", k, v)?;
            }
            writeln!(file, "version = 7")?;
        }
        Ok(())
    }

    pub fn build(&mut self) -> Result<()> {
        if !validate_source(&self.source) {
            return Err(anyhow!("Source folder is not a Hyrule Builder project"));
        }
        self.load_modified_files()?;
        if self.modified_files.is_empty() {
            println!("Nope, nothing to do");
            return Ok(());
        }
        let actor_info_root = self.source_content().join("Actor/ActorInfo");
        if actor_info_root.exists() && self.modified_files.any(|f| f.starts_with(&actor_info_root))
        {
            self.load_actorinfo()?;
        }
        self.build_actors()?;
        self.build_actorinfo()?;
        self.build_events()?;
        self.build_texts()?;
        self.build_packs()?;
        self.build_maps()?;
        self.build_misc()?;
        self.build_rstb()?;
        self.build_meta()?;
        self.update_db()?;
        Ok(())
    }
}

const CRC32: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);

#[inline]
fn hash_name(name: &str) -> u32 {
    CRC32.checksum(name.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{Builder, WarnLevel};
    use botw_utils::hashes::{Platform, StockHashTable};
    use rstb::ResourceSizeTable;
    use rustc_hash::FxBuildHasher;
    use scc::{HashMap as SyncMap, HashSet};
    use std::{
        collections::HashMap,
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    #[test]
    fn test_hash() {
        assert_eq!(super::hash_name("EnemyFortressMgrTag"), 31119);
        // for (i, alg) in [
        //     crc::CRC_32_AIXM,
        //     crc::CRC_32_AUTOSAR,
        //     crc::CRC_32_BASE91_D,
        //     crc::CRC_32_BZIP2,
        //     crc::CRC_32_CD_ROM_EDC,
        //     crc::CRC_32_CKSUM,
        //     crc::CRC_32_ISCSI,
        //     crc::CRC_32_ISO_HDLC,
        //     crc::CRC_32_JAMCRC,
        //     crc::CRC_32_MPEG_2,
        //     crc::CRC_32_XFER,
        // ]
        // .iter()
        // .enumerate()
        // {
        //     let crc: crc::Crc<u32> = crc::Crc::<u32>::new(alg);
        //     if crc.checksum(b"EnemyFortressMgrTag") == 31119 {
        //         println!("{}", i);
        //         return;
        //     }
        // }
        // panic!("None worked!!!");
    }

    #[test]
    fn build_u() {
        std::fs::remove_dir_all("test/project/build").unwrap_or(());
        std::fs::remove_file("test/project/.db").unwrap_or(());
        Builder {
            be: true,
            file_times: HashMap::default(),
            meta: HashMap::default(),
            modified_files: HashSet::with_hasher(FxBuildHasher),
            sorted_modified: std::sync::OnceLock::new(),
            actorinfo: None,
            hash_table: StockHashTable::new(Platform::WiiU),
            size_table: Arc::new(Mutex::new(
                ResourceSizeTable::new_from_stock(rstb::Endian::Big).unwrap(),
            )),
            content: PathBuf::from("content"),
            aoc: PathBuf::from("aoc/0010"),
            output: "test/project/build".into(),
            source: "test/project".into(),
            title_actors: {
                let actors = HashSet::default();
                for actor in super::actor::TITLE_ACTORS.iter().map(|t| t.to_string()) {
                    let _ = actors.insert(actor);
                }
                actors
            },
            title_events: {
                let events = HashSet::default();
                for event in super::event::TITLE_EVENTS
                    .iter()
                    .chain(super::event::NESTED_EVENTS.iter())
                    .map(|t| t.to_string())
                {
                    let _ = events.insert(event);
                }
                events
            },
            compiled: SyncMap::with_hasher(FxBuildHasher),
            verbose: false,
            warn: WarnLevel::Warn,
        }
        .build()
        .unwrap()
    }

    #[test]
    fn glob_test() {
        dbg!(
            glob::glob("test/project/content/Pack/**/*.*")
                .unwrap()
                .filter_map(Result::ok)
                .collect::<Vec<_>>()
        );
    }
}
