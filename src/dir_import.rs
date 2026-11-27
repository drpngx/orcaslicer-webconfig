use crate::fs_access::{LocalFsSaveFileEntry, ScannedFileEntry};
use crate::models::{FilamentDeltaEntry, FilamentSpool, MachineRig, ProcessProfile};
use crate::orca_profile::OrcaProfile;
use crate::threemf::build_zip_archive;
use crate::transformations::{values_are_equivalent, ExternalConflict, PendingDiskUpdate};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub struct DirectoryImportSummary {
  pub user_folder_id: String,
  pub machines: Vec<MachineRig>,
  pub active_machine_id: String,
  pub filaments: Vec<FilamentSpool>,
  pub processes: Vec<ProcessProfile>,
  pub active_process_id: String,
  pub base_profile: OrcaProfile,
  pub conflicts: Vec<ExternalConflict>,
  pub total_files_scanned: usize,
  pub disk_flush_matrix: Vec<String>,
  pub disk_flush_slot_count: usize,
  pub disk_flush_multiplier: f64,
  pub conf_relative_path: String,
}

/// Create a complete `.zip` backup of all scanned directory files
pub fn build_directory_backup_zip(entries: &[ScannedFileEntry]) -> Vec<u8> {
  let refs: Vec<(&str, &[u8])> = entries
    .iter()
    .map(|e| (e.relative_path.as_str(), e.bytes.as_slice()))
    .collect();
  build_zip_archive(&refs)
}

/// Extract all `ScannedFileEntry` items from a `.zip` backup archive
pub fn extract_directory_backup_zip(zip_bytes: &[u8]) -> Result<Vec<ScannedFileEntry>, String> {
  let mut entries = Vec::new();
  let mut pos = 0usize;
  while pos + 30 <= zip_bytes.len() {
    let sig = u32::from_le_bytes([
      zip_bytes[pos],
      zip_bytes[pos + 1],
      zip_bytes[pos + 2],
      zip_bytes[pos + 3],
    ]);
    if sig != 0x0403_4B50 {
      break;
    }
    let method = u16::from_le_bytes([zip_bytes[pos + 8], zip_bytes[pos + 9]]);
    let comp_size = u32::from_le_bytes([
      zip_bytes[pos + 18],
      zip_bytes[pos + 19],
      zip_bytes[pos + 20],
      zip_bytes[pos + 21],
    ]) as usize;
    let name_len = u16::from_le_bytes([zip_bytes[pos + 26], zip_bytes[pos + 27]]) as usize;
    let extra_len = u16::from_le_bytes([zip_bytes[pos + 28], zip_bytes[pos + 29]]) as usize;

    let name_start = pos + 30;
    let data_start = name_start + name_len + extra_len;
    let data_end = data_start + comp_size;

    if data_end > zip_bytes.len() {
      break;
    }

    if method == 0 {
      if let Ok(rel_path) = std::str::from_utf8(&zip_bytes[name_start..name_start + name_len]) {
        let normalized = rel_path.replace('\\', "/");
        if !normalized.ends_with('/') {
          let filename = normalized
            .rsplit('/')
            .next()
            .unwrap_or(&normalized)
            .to_string();
          entries.push(ScannedFileEntry {
            relative_path: normalized,
            filename,
            bytes: zip_bytes[data_start..data_end].to_vec(),
          });
        }
      }
    }

    pos = data_end;
  }

  if entries.is_empty() {
    Err("No valid uncompressed configuration entries found in .zip archive.".to_string())
  } else {
    Ok(entries)
  }
}

/// Strip `# MD5 checksum ...` trailing comments that AnycubicSlicerNext appends to `.conf` files
pub fn clean_conf_json(raw: &str) -> String {
  let mut lines = Vec::new();
  for line in raw.lines() {
    if line.trim_start().starts_with('#') {
      continue;
    }
    lines.push(line);
  }
  lines.join("\n")
}

fn extract_str(val: &serde_json::Value, key: &str) -> Option<String> {
  val.get(key).and_then(|v| {
    if let Some(s) = v.as_str() {
      Some(s.to_string())
    } else if let Some(arr) = v.as_array() {
      arr.first().and_then(|x| x.as_str()).map(|s| s.to_string())
    } else {
      None
    }
  })
}

/// Parse a scanned `AnycubicSlicerNext` or `OrcaSlicer` directory into our internal data structures,
/// understanding user filament and machine configs as transformations from system bases,
/// and flagging any remaining discrepancies as `ExternalConflict` items!
pub fn import_scanned_directory(
  entries: &[ScannedFileEntry],
) -> Result<DirectoryImportSummary, String> {
  if entries.is_empty() {
    return Err(
      "Selected directory contained no readable .json or .conf configuration files.".to_string(),
    );
  }

  let mut system_filaments: HashMap<String, serde_json::Value> = HashMap::new();
  let mut system_machines: HashMap<String, serde_json::Value> = HashMap::new();
  let mut system_processes: HashMap<String, serde_json::Value> = HashMap::new();
  let mut user_filament_files: Vec<(String, serde_json::Value, String)> = Vec::new();
  let mut user_machine_files: Vec<(String, serde_json::Value)> = Vec::new();
  let mut user_process_files: Vec<(String, serde_json::Value)> = Vec::new();
  let mut conf_json: Option<serde_json::Value> = None;
  let mut conf_relative_path = "AnycubicSlicerNext.conf".to_string();
  let mut user_folder_id = "default".to_string();

  for entry in entries {
    let text = match std::str::from_utf8(&entry.bytes) {
      Ok(t) => t,
      Err(_) => continue,
    };

    if entry.filename.ends_with(".conf")
      && (entry.filename.contains("AnycubicSlicer") || entry.filename.contains("OrcaSlicer"))
    {
      conf_relative_path = entry.relative_path.clone();
      let cleaned = clean_conf_json(text);
      if let Ok(v) = serde_json::from_str::<serde_json::Value>(&cleaned) {
        if let Some(pf) = v
          .get("app")
          .and_then(|a| a.get("preset_folder"))
          .and_then(|p| p.as_str())
        {
          if !pf.is_empty() {
            user_folder_id = pf.to_string();
          }
        }
        conf_json = Some(v);
      }
      continue;
    }

    if !entry.filename.ends_with(".json") {
      continue;
    }

    // Skip old version backup folders (`user_backup-*`) so we only import live configs
    if entry.relative_path.contains("user_backup") {
      continue;
    }

    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
      continue;
    };

    let name = extract_str(&val, "name").unwrap_or_else(|| entry.filename.clone());

    if entry.relative_path.starts_with("system/") || entry.relative_path.starts_with("ota/") {
      if entry.relative_path.contains("/filament/") {
        system_filaments.insert(name, val);
      } else if entry.relative_path.contains("/machine/") {
        system_machines.insert(name, val);
      } else if entry.relative_path.contains("/process/") {
        system_processes.insert(name, val);
      }
    } else if entry.relative_path.starts_with("user/") {
      // Detect user folder ID from path `user/<id>/...`
      let parts: Vec<&str> = entry.relative_path.split('/').collect();
      if parts.len() >= 2 && parts[1] != "default" && !parts[1].ends_with(".cereal") {
        user_folder_id = parts[1].to_string();
      }

      if entry.relative_path.contains("/filament/") {
        if entry.relative_path.contains("/filament/base/") {
          system_filaments
            .entry(name.clone())
            .or_insert_with(|| val.clone());
        }
        user_filament_files.push((entry.relative_path.clone(), val, text.to_string()));
      } else if entry.relative_path.contains("/machine/") {
        user_machine_files.push((entry.relative_path.clone(), val));
      } else if entry.relative_path.contains("/process/") {
        user_process_files.push((entry.relative_path.clone(), val));
      }
    }
  }

  // Deduplicate presets mirrored across `user/<user_folder_id>/` and `user/default/` by
  // `(is_base, name)`, preferring the primary `user_folder_id` folder over `user/default/`.
  let prefer_primary_user = |rel: &str| -> bool {
    rel.starts_with(&format!("user/{}/", user_folder_id))
  };
  {
    let mut best_fil_idx: HashMap<(bool, String), usize> = HashMap::new();
    let mut keep = vec![true; user_filament_files.len()];
    for (i, (rel, val, _)) in user_filament_files.iter().enumerate() {
      let key = (
        rel.contains("/filament/base/"),
        extract_str(val, "name").unwrap_or_else(|| rel.clone()),
      );
      if let Some(&prev) = best_fil_idx.get(&key) {
        if prefer_primary_user(rel) && !prefer_primary_user(&user_filament_files[prev].0) {
          keep[prev] = false;
          best_fil_idx.insert(key, i);
        } else {
          keep[i] = false;
        }
      } else {
        best_fil_idx.insert(key, i);
      }
    }
    let mut keep_iter = keep.into_iter();
    user_filament_files.retain(|_| keep_iter.next().unwrap_or(true));
  }
  {
    let mut best_mach_idx: HashMap<String, usize> = HashMap::new();
    let mut keep = vec![true; user_machine_files.len()];
    for (i, (rel, val)) in user_machine_files.iter().enumerate() {
      let key = extract_str(val, "name").unwrap_or_else(|| rel.clone());
      if let Some(&prev) = best_mach_idx.get(&key) {
        if prefer_primary_user(rel) && !prefer_primary_user(&user_machine_files[prev].0) {
          keep[prev] = false;
          best_mach_idx.insert(key, i);
        } else {
          keep[i] = false;
        }
      } else {
        best_mach_idx.insert(key, i);
      }
    }
    let mut keep_iter = keep.into_iter();
    user_machine_files.retain(|_| keep_iter.next().unwrap_or(true));
  }
  {
    let mut best_proc_idx: HashMap<String, usize> = HashMap::new();
    let mut keep = vec![true; user_process_files.len()];
    for (i, (rel, val)) in user_process_files.iter().enumerate() {
      let key = extract_str(val, "name").unwrap_or_else(|| rel.clone());
      if let Some(&prev) = best_proc_idx.get(&key) {
        if prefer_primary_user(rel) && !prefer_primary_user(&user_process_files[prev].0) {
          keep[prev] = false;
          best_proc_idx.insert(key, i);
        } else {
          keep[i] = false;
        }
      } else {
        best_proc_idx.insert(key, i);
      }
    }
    let mut keep_iter = keep.into_iter();
    user_process_files.retain(|_| keep_iter.next().unwrap_or(true));
  }

  // 1. Reconstruct Machine Rigs (detecting Anycubic Kobra S1 with Hardened Steel Nozzle!)
  let mut machines = Vec::new();
  let mut conflicts = Vec::new();
  let mut active_machine_name_from_conf = String::new();
  let mut active_process_name_from_conf = String::new();
  let mut slot_filament_names_from_conf: Vec<String> = Vec::new();
  let mut disk_flush_matrix: Vec<String> = Vec::new();
  let mut disk_flush_slot_count: usize = 0;
  let mut disk_flush_multiplier: f64 = 1.0;
  let mut slot_colors_from_conf: Vec<String> = vec![
    "#658946".to_string(),
    "#E10600".to_string(),
    "#AFAFAF".to_string(),
    "#75787B".to_string(),
    "#CDA077".to_string(),
    "#7841CE".to_string(),
    "#06B6D4".to_string(),
    "#FACC15".to_string(),
  ];

  if let Some(ref c) = conf_json {
    if let Some(fm) = c
      .get("app")
      .and_then(|a| a.get("flush_multiplier"))
      .and_then(|x| x.as_str())
      .and_then(|s| s.parse::<f64>().ok())
    {
      disk_flush_multiplier = fm;
    }
    if let Some(m) = c
      .get("presets")
      .and_then(|p| p.get("machine"))
      .and_then(|x| x.as_str())
    {
      active_machine_name_from_conf = m.to_string();
    }
    // Extract active slot filaments, colors, process, and `flush_volumes_matrix` from `anycubic_presets`
    // Prefer a preset with `OC -` filaments or the exact active machine
    if let Some(arr) = c.get("anycubic_presets").and_then(|a| a.as_array()) {
      let mut best_priority = 0usize;
      for preset in arr {
        let mach = preset.get("machine").and_then(|m| m.as_str()).unwrap_or("");
        if mach.contains(".3mf)") {
          continue;
        }
        let mut f_names = Vec::new();
        for key in [
          "filament",
          "filament_01",
          "filament_02",
          "filament_03",
          "filament_04",
          "filament_05",
          "filament_06",
          "filament_07",
          "filament_08",
          "filament_09",
          "filament_10",
          "filament_11",
          "filament_12",
          "filament_13",
          "filament_14",
          "filament_15",
        ] {
          if let Some(fnm) = preset.get(key).and_then(|v| v.as_str()) {
            let trimmed = fnm.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('(') {
              let clean_fnm = crate::models::strip_embedded_3mf_suffix(trimmed);
              f_names.push(clean_fnm.to_string());
            }
          }
        }
        let oc_fil_count = f_names
          .iter()
          .filter(|n| n.starts_with("OC -") || n.starts_with("OC:"))
          .count();
        let is_exact_active =
          !active_machine_name_from_conf.is_empty() && mach == active_machine_name_from_conf;
        let priority = if oc_fil_count >= 2 && (mach.contains("Kobra S1") || mach.starts_with("OC"))
        {
          40 + oc_fil_count
        } else if is_exact_active && oc_fil_count > 0 {
          30 + oc_fil_count
        } else if is_exact_active {
          20
        } else if (mach.contains("Kobra S1") || mach.starts_with("OC")) && oc_fil_count > 0 {
          15 + oc_fil_count
        } else if mach.contains("Kobra S1") {
          10
        } else {
          0
        };
        if priority > best_priority && !f_names.is_empty() {
          best_priority = priority;
          if let Some(proc_str) = preset.get("process").and_then(|p| p.as_str()) {
            active_process_name_from_conf = proc_str.to_string();
          }
          slot_filament_names_from_conf = f_names;
          if let Some(cols) = preset.get("filament_colors").and_then(|fc| fc.as_str()) {
            let parsed_cols: Vec<String> = cols
              .split(',')
              .filter(|s| !s.trim().is_empty())
              .map(|s| s.trim().to_string())
              .collect();
            if !parsed_cols.is_empty() {
              slot_colors_from_conf = parsed_cols;
            }
          }
          if let Some(fmat) = preset
            .get("flush_volumes_matrix")
            .and_then(|fm| fm.as_str())
          {
            let parsed_cells: Vec<String> = fmat
              .split('|')
              .filter(|s| !s.trim().is_empty())
              .map(|s| {
                s.trim()
                  .parse::<f64>()
                  .map(|v| format!("{:.0}", v.round()))
                  .unwrap_or_else(|_| "0".to_string())
              })
              .collect();
            if parsed_cells.len() > 1 {
              let n = (parsed_cells.len() as f64).sqrt().round() as usize;
              if n * n == parsed_cells.len() {
                disk_flush_slot_count = n;
              }
              disk_flush_matrix = parsed_cells;
            }
          }
        }
      }
    }
  }

  // `printer_timestamp` of each imported OC machine preset (name -> timestamp), used to pick the
  // most recently saved OC rig as active when the conf-bound machine no longer exists.
  let mut oc_machine_timestamps: HashMap<String, String> = HashMap::new();
  // Detect stale `OC -` machine incarnations left over from a nozzle swap: among OC machine presets
  // sharing the same title base + nozzle diameter (e.g. `OC - Kobra S1 • 0.4 Hardened` saved at
  // 17:38:30 vs `OC - Kobra S1 • 0.4 Diamondback +FlowTech` saved at 17:38:35), only the most
  // recently saved one (`printer_timestamp`) is the current rig — older ones are skipped here so
  // their preset files get pruned on the next Save instead of lingering in the slicer's dropdowns.
  let mut newest_oc_incarnation: HashMap<(String, String), (String, String)> = HashMap::new();
  for (rel_path, m_val) in &user_machine_files {
    let name = extract_str(m_val, "name").unwrap_or_default();
    if !(name.starts_with("OC -") || name.starts_with("OC:")) {
      continue;
    }
    let Some((base, diam, _tag)) = crate::models::split_oc_nozzle_title(&name) else {
      continue;
    };
    let ts = extract_str(m_val, "printer_timestamp").unwrap_or_default();
    let key = (base, diam);
    match newest_oc_incarnation.get(&key) {
      Some((best_ts, _)) if *best_ts >= ts => {}
      _ => {
        newest_oc_incarnation.insert(key, (ts, rel_path.clone()));
      }
    }
  }

  for (rel_path, m_val) in &user_machine_files {
    let name = extract_str(m_val, "name").unwrap_or_else(|| "User Machine".to_string());
    let inherits =
      extract_str(m_val, "inherits").unwrap_or_else(|| "Anycubic Kobra S1 0.4 nozzle".to_string());
    let raw_noz_type =
      extract_str(m_val, "nozzle_type").unwrap_or_else(|| "hardened_steel".to_string());
    // Skip stale OC incarnations (an older nozzle preset of the same rig); the newest one wins.
    if name.starts_with("OC -") || name.starts_with("OC:") {
      if let Some((base, diam, _tag)) = crate::models::split_oc_nozzle_title(&name) {
        if newest_oc_incarnation
          .get(&(base, diam))
          .map(|(_, newest_rel)| newest_rel != rel_path)
          .unwrap_or(false)
        {
          continue;
        }
      }
      oc_machine_timestamps.insert(
        name.clone(),
        extract_str(m_val, "printer_timestamp").unwrap_or_default(),
      );
    }
    let name_low = name.to_lowercase();
    let notes_low = extract_str(m_val, "printer_notes")
      .or_else(|| extract_str(m_val, "notes"))
      .unwrap_or_default()
      .to_lowercase();
    let (nozzle_type, nozzle_material) = if name_low.contains("diamond")
      || notes_low.contains("diamondback")
      || raw_noz_type == "diamondback"
    {
      ("diamondback".to_string(), "Diamondback PCD".to_string())
    } else if name_low.contains("ruby") || notes_low.contains("ruby_brass") {
      ("ruby_brass".to_string(), "Ruby-Tipped Brass".to_string())
    } else if name_low.contains("cm2") || notes_low.contains("cm2") {
      ("cm2".to_string(), "MicroSwiss CM2 Hardened".to_string())
    } else if name_low.contains("cht") || notes_low.contains("cht") || raw_noz_type == "cht" {
      ("cht".to_string(), "Bi-Metal CHT".to_string())
    } else if name_low.contains("brass")
      || notes_low.contains("orca_brass")
      || raw_noz_type == "brass"
    {
      ("orca_brass".to_string(), "Brass".to_string())
    } else {
      ("hardened_steel".to_string(), "Hardened Steel".to_string())
    };

    let base_sys = system_machines.get(&inherits);
    // System base (`Anycubic Kobra S1 0.4 nozzle`) uses 0.8mm retract @ 40mm/s, 0mm cut retract.
    // Nozzle material (Brass vs. Hardened Steel) does NOT change retraction speed or length.
    let base_retract_speed = base_sys
      .and_then(|b| extract_str(b, "retraction_speed"))
      .unwrap_or_else(|| "40".to_string());
    let base_retract_len = base_sys
      .and_then(|b| extract_str(b, "retraction_length"))
      .unwrap_or_else(|| "0.8".to_string());
    let base_cut_retract = base_sys
      .and_then(|b| extract_str(b, "retraction_distances_when_cut"))
      .unwrap_or_else(|| "0".to_string());

    let expected_retract_speed = base_retract_speed.clone();
    let expected_retract_len = base_retract_len.clone();
    let expected_cut_retract = "18".to_string();

    let disk_retract_speed = extract_str(m_val, "retraction_speed");
    let disk_retract_len = extract_str(m_val, "retraction_length");
    let disk_cut_retract = extract_str(m_val, "retraction_distances_when_cut");

    let effective_disk_speed = disk_retract_speed
      .clone()
      .unwrap_or_else(|| base_retract_speed.clone());
    let effective_disk_len = disk_retract_len
      .clone()
      .unwrap_or_else(|| base_retract_len.clone());
    let effective_disk_cut = disk_cut_retract
      .clone()
      .unwrap_or_else(|| base_cut_retract.clone());

    let is_oc_machine = name.starts_with("OC -") || name.starts_with("OC:");

    if !is_oc_machine && !values_are_equivalent(&effective_disk_speed, &expected_retract_speed) {
      conflicts.push(ExternalConflict {
        param_key: format!("machine:retraction_speed ({})", name),
        param_label: format!("Machine Retraction Speed [{}]", name),
        base_value: format!("{} mm/s (System Machine Base)", base_retract_speed),
        expected_derived_value: format!(
          "{} mm/s (Stock Direct-Drive Standard)",
          expected_retract_speed
        ),
        actual_external_value: format!("{} mm/s", effective_disk_speed),
        modifying_rule_id: "Machine Retraction Override on Disk".to_string(),
        source_relative_path: rel_path.clone(),
        json_field_key: "retraction_speed".to_string(),
        clean_raw_value: expected_retract_speed.clone(),
        disk_raw_value: effective_disk_speed,
      });
    }

    if !is_oc_machine && !values_are_equivalent(&effective_disk_len, &expected_retract_len) {
      conflicts.push(ExternalConflict {
        param_key: format!("machine:retraction_length ({})", name),
        param_label: format!("Machine Retraction Length [{}]", name),
        base_value: format!("{} mm (System Machine Base)", base_retract_len),
        expected_derived_value: format!(
          "{} mm (Stock Direct-Drive Standard)",
          expected_retract_len
        ),
        actual_external_value: format!("{} mm", effective_disk_len),
        modifying_rule_id: "Machine Retraction Override on Disk".to_string(),
        source_relative_path: rel_path.clone(),
        json_field_key: "retraction_length".to_string(),
        clean_raw_value: expected_retract_len.clone(),
        disk_raw_value: effective_disk_len.clone(),
      });
    }

    if !is_oc_machine && !values_are_equivalent(&effective_disk_cut, &expected_cut_retract) {
      let actual_desc = if disk_cut_retract.is_some() {
        format!("{} mm", effective_disk_cut)
      } else {
        format!("{} mm (Inherited System Base)", effective_disk_cut)
      };
      conflicts.push(ExternalConflict {
        param_key: format!("machine:retraction_distances_when_cut ({})", name),
        param_label: format!("Cut Retraction Distance [{}]", name),
        base_value: format!("{} mm (System Machine Base)", base_cut_retract),
        expected_derived_value: format!("{} mm (ACE Pro Cutter Rule)", expected_cut_retract),
        actual_external_value: actual_desc,
        modifying_rule_id: "Multi-Material Tip Forming & Anti-Clog Rule (AMS / ACE Pro)"
          .to_string(),
        source_relative_path: rel_path.clone(),
        json_field_key: "retraction_distances_when_cut".to_string(),
        clean_raw_value: expected_cut_retract,
        disk_raw_value: effective_disk_cut,
      });
    }

    let is_active = if !active_machine_name_from_conf.is_empty() {
      name == active_machine_name_from_conf
    } else {
      machines.is_empty()
    };

    // Reconstruct rig add-ons from the `printer_notes` "Add-Ons: ..." segment (written by
    // `generate_descriptive_notes`, using friendly names now and raw ids in older saves) so a
    // disk round-trip keeps the FlowTech hotend / duct / hollow covers installed.
    let mut addons = Vec::new();
    if let Some((_, rest)) = notes_low.split_once("add-ons:") {
      let seg = rest.split_once("weather:").map(|(s, _)| s).unwrap_or(rest);
      if !seg.contains("stock") {
        if seg.contains("flowtech") {
          addons.push("flowtech_hotend".to_string());
        }
        if seg.contains("duct") {
          addons.push("microswiss_duct".to_string());
        }
        if seg.contains("hollow") {
          addons.push("hollow_front_back_covers".to_string());
        }
      }
    }
    if name.contains("NewStartcode V4") {
      addons.push("hollow_front_back_covers".to_string());
    }
    // MicroSwiss nozzles (Diamondback/CM2/CHT/Plated Brass) ONLY fit the MicroSwiss FlowTech
    // all-metal hotend — they are not independent, so the hotend is implied by the nozzle.
    if MachineRig::is_microswiss_nozzle_type(&nozzle_type)
      && !addons.iter().any(|a| a == "flowtech_hotend")
    {
      addons.push("flowtech_hotend".to_string());
    }

    let cat = crate::catalog::load_merged_catalog();
    let raw_printer_model = extract_str(m_val, "printer_model")
      .or_else(|| {
        extract_str(m_val, "inherits").and_then(|inh| {
          inh
            .rsplit_once(" nozzle")
            .and_then(|(prefix, _)| prefix.rsplit_once(' ').map(|(m, _)| m.trim().to_string()))
        })
      })
      .filter(|s| !s.trim().is_empty())
      .unwrap_or_else(|| "Anycubic Kobra S1".to_string());
    let cm_opt = cat.find_machine(&raw_printer_model);
    let resolved_printer_model = cm_opt
      .map(|cm| cm.name.clone())
      .unwrap_or(raw_printer_model);
    let resolved_bed_size = cm_opt
      .map(|cm| cm.build_volume.clone())
      .unwrap_or_else(|| "250 × 250 × 250 mm".to_string());
    let resolved_kinematics = cm_opt
      .map(|cm| cm.kinematics.clone())
      .unwrap_or_else(|| "CoreXY Enclosed S-Series".to_string());
    let resolved_noz_diam = extract_str(m_val, "nozzle_diameter")
      .or_else(|| extract_str(m_val, "printer_variant"))
      .filter(|s| s.trim().parse::<f64>().is_ok())
      .unwrap_or_else(|| {
        cm_opt
          .map(|cm| format!("{:.1}", cm.default_nozzle_diameter))
          .unwrap_or_else(|| "0.4".to_string())
      });
    let resolved_ace_units = if let Some((_, rest)) = notes_low.split_once("double ace") {
      let _ = rest;
      2
    } else if notes_low.contains("single ace") || notes_low.contains("4-slot") {
      1
    } else if notes_low.contains("single-spool") || notes_low.contains("direct spool") {
      0
    } else if let Some(cm) = cm_opt {
      if cm.default_ams_id == "none_single_spool" {
        0
      } else if resolved_printer_model == "Anycubic Kobra S1" {
        2
      } else {
        1
      }
    } else {
      2
    };
    let resolved_retract_default = cm_opt
      .map(|cm| cm.default_retraction_mm as f64)
      .filter(|&v| v > 0.0)
      .unwrap_or(0.80);

    let mut rig = MachineRig {
      id: name.to_lowercase().replace([' ', '-', '.'], "_"),
      name: name.clone(),
      printer_model: resolved_printer_model.clone(),
      bed_size: resolved_bed_size,
      kinematics: resolved_kinematics,
      firmware: if resolved_printer_model.starts_with("Anycubic") {
        "Klipper (AnycubicSlicerNext 2.0.0.3)".to_string()
      } else {
        "OrcaSlicer v2.5.1".to_string()
      },
      hotend: format!("{} Stock Hotend", resolved_printer_model),
      nozzle_type,
      nozzle_material: nozzle_material.clone(),
      nozzle_name: format!("{} {}mm", nozzle_material, resolved_noz_diam),
      nozzle_diameter: resolved_noz_diam,
      nozzle_hrc: 55,
      max_volumetric_flow_limit: crate::catalog::machine_constants(&resolved_printer_model)
        .max_volumetric_speed_mm3s as f64,
      max_volumetric_flow: format!(
        "{:.1} mm³/s",
        crate::catalog::machine_constants(&resolved_printer_model).max_volumetric_speed_mm3s
      ),
      base_retraction_length: disk_retract_len
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(resolved_retract_default),
      melt_zone_multiplier: 1.07,
      ace_pro_units: resolved_ace_units,
      addons,
      max_speed: "600 mm/s".to_string(),
      max_accel: "20,000 mm/s²".to_string(),
      is_active,
      applied_transformations: vec![
        "Thermal Conductivity & Nozzle Material Rule".to_string(),
        "Volumetric Speed Ceiling Rule".to_string(),
        "Upgraded Flushing Volume Matrix (Lua)".to_string(),
      ],
      notes: String::new(),
      source_disk_profile: Some(rel_path.clone()),
      climate_preset: "temperate".to_string(),
      ambient_temp_c: 22,
      humidity_pct: 45,
    };
    let (_, hrc) = rig.orca_machine_nozzle_type_and_hrc();
    rig.nozzle_hrc = hrc;
    // The FlowTech hotend add-on also updates the rig's hotend field (stock name otherwise).
    if rig.addons.iter().any(|a| a == "flowtech_hotend") {
      rig.hotend = "MicroSwiss FlowTech All-Metal Hotend".to_string();
    }
    let disk_notes = extract_str(m_val, "printer_notes")
      .or_else(|| extract_str(m_val, "notes"))
      .unwrap_or_default();
    if disk_notes.trim().is_empty() {
      rig.notes = rig.generate_descriptive_notes();
    } else {
      rig.notes = format!(
        "{}\n{}",
        disk_notes.trim(),
        rig.generate_descriptive_notes()
      );
    }
    machines.push(rig);
  }

  if !machines.iter().any(|m| m.name.starts_with("OC -")) {
    let mut oc_rig = MachineRig::kobra_s1_hardened_steel_png();
    oc_rig.is_active = !machines.iter().any(|m| m.is_active);
    machines.push(oc_rig);
  }

  // If nothing ended up active (e.g. the conf-bound machine was skipped above as a stale OC
  // incarnation), activate the most recently saved OC rig — the newest `OC -` machine preset on
  // disk is the rig the user last saved (e.g. right after a nozzle swap renamed every preset).
  let mut newest_oc_rig: Option<(String, usize)> = None;
  for (idx, m) in machines.iter().enumerate() {
    if !(m.name.starts_with("OC -") || m.name.starts_with("OC:")) {
      continue;
    }
    let ts = oc_machine_timestamps
      .get(&m.name)
      .cloned()
      .unwrap_or_default();
    match &newest_oc_rig {
      Some((best_ts, _)) if *best_ts >= ts => {}
      _ => newest_oc_rig = Some((ts, idx)),
    }
  }
  if !machines.iter().any(|m| m.is_active) {
    if let Some((_, idx)) = newest_oc_rig {
      machines[idx].is_active = true;
    }
  }

  // OC filament presets on disk are governed by the newest OC machine preset's nozzle tag; older
  // `OC -` filament files carrying a different tag (e.g. `• 0.4 Hardened` after a Diamondback
  // swap) are stale incarnations and are skipped during filament import below.
  // Only trust this when the newest OC rig actually came from disk with a `printer_timestamp`.
  let oc_governing_tag: Option<String> = match &newest_oc_rig {
    Some((ts, idx)) if !ts.is_empty() => {
      machines.get(*idx).map(|m| m.short_nozzle_tag().to_string())
    }
    _ => None,
  };

  let active_machine_id = machines
    .iter()
    .find(|m| m.is_active)
    .or_else(|| machines.first())
    .map(|m| m.id.clone())
    .unwrap_or_else(|| "kobra_s1_hs_png".to_string());

  // 2. Reconstruct Filaments as Transformations from System Base
  // Note:
  // - Profiles inside `filament/base/` (or with `"inherits": ""`) are standalone third-party base filaments
  //   (such as `CHCKX PETG PCTG @Anycubic Kobra S1 0.4 nozzle` where PCTG prints at 260°C nozzle / 85°C bed,
  //   or `FLASHFORGE PLA Carbon @Anycubic Kobra S1 0.4 nozzle` which is a 205°C/55°C base profile without a `_HS` field).
  //   Standalone base profiles are their own baseline and must NOT be diffed against Anycubic PETG (235°C) or Anycubic PLA-CF (220°C/65°C)!
  let mut filaments = Vec::new();
  for (idx, (rel_path, f_val, raw_text)) in user_filament_files.iter().enumerate() {
    let name = extract_str(f_val, "name").unwrap_or_else(|| format!("Filament #{}", idx + 1));
    // Skip stale `OC -` filament incarnations from an older nozzle (e.g. `OC - PETG • 0.4 Hardened`
    // lingering after the rig switched to Diamondback): OC filament presets are governed by the
    // newest OC machine preset, so files tagged with a different nozzle are leftovers whose files
    // are pruned on the next Save instead of showing up twice in the slicer's dropdowns.
    if name.starts_with("OC -") || name.starts_with("OC:") {
      if let (Some(governing_tag), Some((_, _, file_tag))) = (
        &oc_governing_tag,
        crate::models::split_oc_nozzle_title(&name),
      ) {
        if !file_tag.eq_ignore_ascii_case(governing_tag) {
          continue;
        }
      }
    }
    let raw_inherits = extract_str(f_val, "inherits").unwrap_or_default();
    let is_oc_managed_filament = name.starts_with("OC -") || name.starts_with("OC:");
    let is_standalone_base_file = rel_path.contains("/filament/base/")
      || raw_inherits.trim().is_empty()
      || is_oc_managed_filament;

    // Determine actual material type from profile name or `filament_type` field via `constants.json`
    let c = crate::constants::constants();
    let disk_fil_type = extract_str(f_val, "filament_type");
    // Undo the `anycubic_pctg_as_petg` declaration (PCTG exported as PETG, or PC-CF exported as PC
    // for AnycubicSlicerNext / ACE Pro 2) so spools keep their true polymer temperature brackets
    // after a round-trip through disk.
    let disk_fil_type = match disk_fil_type {
      Some(t)
        if t.to_uppercase().starts_with("PETG")
          && extract_str(f_val, "filament_notes")
            .map(|n| n.contains(crate::threemf::PCTG_AS_PETG_NOTE_MARKER))
            .unwrap_or(false) =>
      {
        Some(format!("PCTG{}", &t["PETG".len()..]))
      }
      Some(t)
        if t.eq_ignore_ascii_case("PC")
          && extract_str(f_val, "filament_notes")
            .map(|n| n.contains(crate::threemf::PCCF_AS_PC_NOTE_MARKER))
            .unwrap_or(false) =>
      {
        Some("PC-CF".to_string())
      }
      other => other,
    };
    let inherited_fil_type = system_filaments
      .get(&raw_inherits)
      .and_then(|b| extract_str(b, "filament_type"));
    let oc_notes_header = extract_str(f_val, "filament_notes")
      .as_deref()
      .and_then(|n| c.parse_oc_filament_notes_header(n));
    let raw_mat_type = if let Some((_, ref nm, _)) = oc_notes_header {
      nm.clone()
    } else {
      c.detect_polymer_from_profile_texts(
        &name,
        disk_fil_type.as_deref(),
        inherited_fil_type.as_deref(),
      )
    };
    let mat_type = c.base_material_code(&raw_mat_type).to_string();
    let poly_cfg = c.lookup_polymer(&mat_type);

    // Resolve true system base matching the actual `mat_type` and active machine
    let finish_hint = oc_notes_header
      .as_ref()
      .map(|(_, _, nf)| nf.as_str())
      .unwrap_or("Basic");
    let active_rig_for_fil = machines
      .iter()
      .find(|m| m.id == active_machine_id)
      .or_else(|| machines.first());
    let (fil_model, fil_noz) = active_rig_for_fil
      .map(|r| (r.printer_model.as_str(), r.formatted_nozzle_diameter()))
      .unwrap_or_else(|| ("Anycubic Kobra S1", "0.4".to_string()));
    let default_inherits_candidate = crate::catalog::load_merged_catalog()
      .resolve_filament_inherits(fil_model, &fil_noz, &mat_type, finish_hint);
    let canonical_base_name: &str = if system_filaments.contains_key(&default_inherits_candidate) {
      &default_inherits_candidate
    } else if poly_cfg.family == "PA"
      && system_filaments.contains_key("yxpoler PA @Anycubic Kobra S1 0.4 nozzle")
    {
      "yxpoler PA @Anycubic Kobra S1 0.4 nozzle"
    } else {
      &default_inherits_candidate
    };

    let inherited_sys = if !raw_inherits.is_empty() {
      system_filaments.get(&raw_inherits)
    } else {
      None
    };
    let inherited_mat_matches = inherited_sys
      .and_then(|b| extract_str(b, "filament_type"))
      .map(|m| {
        m.eq_ignore_ascii_case(&mat_type)
          || FilamentSpool::polymer_family_key(&m) == FilamentSpool::polymer_family_key(&mat_type)
      })
      .unwrap_or(false);

    let (resolved_inherits_name, base_sys) = if is_oc_managed_filament {
      if !raw_inherits.is_empty() && inherited_mat_matches {
        (raw_inherits.clone(), inherited_sys)
      } else {
        (
          canonical_base_name.to_string(),
          system_filaments.get(canonical_base_name),
        )
      }
    } else if is_standalone_base_file {
      (format!("Standalone Base ({})", mat_type), None)
    } else if inherited_mat_matches {
      (raw_inherits.clone(), inherited_sys)
    } else {
      (
        canonical_base_name.to_string(),
        system_filaments.get(canonical_base_name),
      )
    };

    // Determine system Brass and system Hardened Steel (_HS) baselines separately
    // so we NEVER diff Brass values (`nozzle_temperature` / `nozzle_temperature_BRASS`)
    // against Hardened Steel values (`nozzle_temperature_HS`).
    let default_mat_brass_temp = poly_cfg.default_brass_nozzle_c;

    let explicit_hs_opt: Option<i32> =
      extract_str(f_val, "nozzle_temperature_HS").and_then(|s| s.parse().ok());
    let explicit_brass_opt: Option<i32> =
      extract_str(f_val, "nozzle_temperature_BRASS").and_then(|s| s.parse().ok());
    let explicit_generic_opt: Option<i32> =
      extract_str(f_val, "nozzle_temperature").and_then(|s| s.parse().ok());

    let sys_brass_temp: i32 = if is_standalone_base_file {
      explicit_brass_opt
        .or(explicit_generic_opt)
        .unwrap_or(default_mat_brass_temp)
    } else {
      base_sys
        .and_then(|b| {
          extract_str(b, "nozzle_temperature_BRASS")
            .or_else(|| extract_str(b, "nozzle_temperature"))
        })
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(default_mat_brass_temp)
    };

    let sys_hs_temp_opt: Option<i32> = if is_standalone_base_file {
      explicit_hs_opt.or_else(|| explicit_generic_opt.map(|t| t + 5))
    } else {
      base_sys
        .and_then(|b| extract_str(b, "nozzle_temperature_HS"))
        .and_then(|s| s.parse::<i32>().ok())
    };
    let expected_hs_temp: i32 = sys_hs_temp_opt.unwrap_or(sys_brass_temp + 5);

    // Like-for-like baseline and disk temperature for the active Hardened Steel rig:
    // If a standalone base file (like FLASHFORGE PLA Carbon) only defines `nozzle_temperature: 205` (no `_HS`),
    // its Brass base is 205°C and its Hardened Steel (+5°C thermal rule) effective temp is 210°C!
    let base_nozzle_temp: i32 = if is_standalone_base_file {
      explicit_hs_opt.unwrap_or(sys_brass_temp)
    } else {
      sys_hs_temp_opt.unwrap_or(sys_brass_temp)
    };
    let disk_nozzle_temp: i32 = if let Some(hs_val) = explicit_hs_opt {
      hs_val
    } else if is_standalone_base_file {
      // Standalone base file without `_HS`: apply +5°C Hardened Steel thermal rule cleanly without a false conflict
      sys_brass_temp + 5
    } else {
      explicit_generic_opt.unwrap_or(expected_hs_temp)
    };

    let default_mat_bed_temp = poly_cfg.default_bed_c;

    let disk_bed_opt: Option<i32> = extract_str(f_val, "textured_plate_temp")
      .or_else(|| extract_str(f_val, "hot_plate_temp"))
      .and_then(|s| s.parse().ok());

    let base_bed_temp: i32 = if is_standalone_base_file {
      disk_bed_opt.unwrap_or(default_mat_bed_temp)
    } else {
      base_sys
        .and_then(|b| {
          extract_str(b, "textured_plate_temp").or_else(|| extract_str(b, "hot_plate_temp"))
        })
        .and_then(|s| s.parse().ok())
        .unwrap_or(default_mat_bed_temp)
    };

    let disk_bed_temp: i32 = disk_bed_opt.unwrap_or(base_bed_temp);

    let flow_ratio: f32 = extract_str(f_val, "filament_flow_ratio")
      .or_else(|| base_sys.and_then(|b| extract_str(b, "filament_flow_ratio")))
      .and_then(|s| s.parse().ok())
      .unwrap_or(poly_cfg.default_flow_ratio);

    let pressure_advance: f32 = extract_str(f_val, "pressure_advance")
      .or_else(|| base_sys.and_then(|b| extract_str(b, "pressure_advance")))
      .and_then(|s| s.parse().ok())
      .unwrap_or(poly_cfg.default_pressure_advance);

    let max_vol: f32 = extract_str(f_val, "filament_max_volumetric_speed")
      .or_else(|| base_sys.and_then(|b| extract_str(b, "filament_max_volumetric_speed")))
      .and_then(|s| s.parse().ok())
      .unwrap_or(poly_cfg.default_max_volumetric_speed);

    // Analyze `nozzle_temperature_HS` like-for-like (System HS vs. User HS, or System single-temp +5°C HS rule)
    let mut deltas = Vec::new();
    let matches_hs_rule =
      is_standalone_base_file || (disk_nozzle_temp - expected_hs_temp).abs() <= 2;
    let base_hs_label = if is_standalone_base_file {
      format!("{}°C (Standalone Base)", base_nozzle_temp)
    } else if let Some(sys_hs) = sys_hs_temp_opt {
      format!("{}°C (System HS)", sys_hs)
    } else {
      format!("{}°C (System Base)", sys_brass_temp)
    };
    let expected_hs_label = if is_standalone_base_file {
      format!("{}°C ({} HS Baseline)", disk_nozzle_temp, mat_type)
    } else if let Some(sys_hs) = sys_hs_temp_opt {
      format!("{}°C (System HS Baseline)", sys_hs)
    } else {
      format!("{}°C (Hardened Steel +5°C Rule)", expected_hs_temp)
    };

    if disk_nozzle_temp != base_nozzle_temp {
      deltas.push(FilamentDeltaEntry {
        param_key: "nozzle_temperature_HS".to_string(),
        base_value: base_hs_label.clone(),
        disk_value: format!("{}°C", disk_nozzle_temp),
        reconstructed_by_lua: matches_hs_rule,
        rule_explanation: if is_standalone_base_file {
          if explicit_hs_opt.is_some() {
            format!(
              "Standalone {} base profile ({}°C HS / {}°C Brass)",
              mat_type, disk_nozzle_temp, sys_brass_temp
            )
          } else {
            format!(
              "Standalone {} base ({}°C Brass + 5°C Hardened Steel Rule → {}°C)",
              mat_type, sys_brass_temp, disk_nozzle_temp
            )
          }
        } else if matches_hs_rule {
          if sys_hs_temp_opt.is_some() {
            format!(
              "Matches system Hardened Steel baseline ({}°C)",
              disk_nozzle_temp
            )
          } else {
            format!(
              "Reconstructed by Hardened Steel Thermal Rule (+{}°C over {}°C System Base)",
              disk_nozzle_temp - sys_brass_temp,
              sys_brass_temp
            )
          }
        } else {
          format!(
            "User HS override ({}°C on disk vs {})",
            disk_nozzle_temp, expected_hs_label
          )
        },
      });
    }

    if !matches_hs_rule && !is_standalone_base_file {
      let actual_label = if explicit_hs_opt.is_none() {
        format!("{}°C (Missing _HS field on disk)", disk_nozzle_temp)
      } else {
        format!("{}°C (User HS Override)", disk_nozzle_temp)
      };

      conflicts.push(ExternalConflict {
        param_key: format!("filament:{}:nozzle_temperature_HS", name),
        param_label: format!("{} — Nozzle Temp (HS)", name),
        base_value: format!("{} • {}", base_hs_label, resolved_inherits_name),
        expected_derived_value: expected_hs_label,
        actual_external_value: actual_label,
        modifying_rule_id: "Thermal Conductivity & Nozzle Material Rule".to_string(),
        source_relative_path: rel_path.clone(),
        json_field_key: "nozzle_temperature_HS".to_string(),
        clean_raw_value: expected_hs_temp.to_string(),
        disk_raw_value: disk_nozzle_temp.to_string(),
      });
    }

    // Bed adhesion rule (+5°C over stock Textured PEI bed temp for PLA/PETG user overrides)
    let expected_bed_adhesion =
      if !is_standalone_base_file && (mat_type == "PLA" || mat_type == "PETG") {
        base_bed_temp + 5
      } else {
        base_bed_temp
      };
    if disk_bed_temp != base_bed_temp {
      let matches_bed_rule = (disk_bed_temp - expected_bed_adhesion).abs() <= 2;
      deltas.push(FilamentDeltaEntry {
        param_key: "textured_plate_temp".to_string(),
        base_value: format!("{}°C", base_bed_temp),
        disk_value: format!("{}°C", disk_bed_temp),
        reconstructed_by_lua: matches_bed_rule,
        rule_explanation: if matches_bed_rule {
          format!(
            "Reconstructed by Bed Adhesion / Hotbed Rule (+{}°C over base {}°C)",
            disk_bed_temp - base_bed_temp,
            base_bed_temp
          )
        } else {
          format!(
            "Custom bed temp delta ({}°C vs base {}°C; Rule expects {}°C)",
            disk_bed_temp, base_bed_temp, expected_bed_adhesion
          )
        },
      });

      if !is_standalone_base_file
        && (disk_bed_temp - expected_bed_adhesion).abs() > 0
        && (mat_type == "PLA" || mat_type == "PETG")
      {
        conflicts.push(ExternalConflict {
          param_key: format!("filament:{}:textured_plate_temp", name),
          param_label: format!("{} — Textured Plate Temp", name),
          base_value: format!("{}°C ({} Base)", base_bed_temp, mat_type),
          expected_derived_value: format!("{}°C (Bed Adhesion +5°C Rule)", expected_bed_adhesion),
          actual_external_value: format!("{}°C", disk_bed_temp),
          modifying_rule_id: "First-Layer Squish & Bed Adhesion Rule".to_string(),
          source_relative_path: rel_path.clone(),
          json_field_key: "textured_plate_temp".to_string(),
          clean_raw_value: expected_bed_adhesion.to_string(),
          disk_raw_value: disk_bed_temp.to_string(),
        });
      }
    }

    // Flag cross-polymer inheritance mismatch (e.g. `yxpoler Nylon blue PA6` (`PA`) inheriting from `yxpoler ABS blue` (`ABS`))
    if !is_standalone_base_file && !raw_inherits.is_empty() && !inherited_mat_matches {
      let wrong_parent_mat = inherited_sys
        .and_then(|b| extract_str(b, "filament_type"))
        .unwrap_or_else(|| "Mismatched Base".to_string());
      deltas.push(FilamentDeltaEntry {
        param_key: "inherits".to_string(),
        base_value: format!("{} ({})", canonical_base_name, mat_type),
        disk_value: format!("{} ({})", raw_inherits, wrong_parent_mat),
        reconstructed_by_lua: false,
        rule_explanation: format!(
          "Unsafe cross-polymer inheritance on disk: {} filament inherits from {} ({}) profile!",
          mat_type, raw_inherits, wrong_parent_mat
        ),
      });
      conflicts.push(ExternalConflict {
        param_key: format!("filament:{}:inherits", name),
        param_label: format!("{} — Inherited Base Profile (Polymer Mismatch)", name),
        base_value: format!("{} ({} Base)", canonical_base_name, mat_type),
        expected_derived_value: canonical_base_name.to_string(),
        actual_external_value: format!("{} ({})", raw_inherits, wrong_parent_mat),
        modifying_rule_id: "Polymer Compatibility & Inheritance Guard".to_string(),
        source_relative_path: rel_path.clone(),
        json_field_key: "inherits".to_string(),
        clean_raw_value: canonical_base_name.to_string(),
        disk_raw_value: raw_inherits.clone(),
      });
    }

    // Flag excessive part cooling fan on warp-prone engineering polymers (ABS / ASA / PA / PC)
    if poly_cfg.is_warp_prone() {
      if let Some(fan_hs) =
        extract_str(f_val, "fan_max_speed_HS").and_then(|s| s.parse::<i32>().ok())
      {
        let fan_brass = extract_str(f_val, "fan_max_speed_BRASS")
          .and_then(|s| s.parse::<i32>().ok())
          .unwrap_or(20);
        if fan_hs > 35 && fan_brass <= 35 {
          deltas.push(FilamentDeltaEntry {
            param_key: "fan_max_speed_HS".to_string(),
            base_value: format!("{}% (Brass Base)", fan_brass),
            disk_value: format!("{}% (Unsafe HS Fan)", fan_hs),
            reconstructed_by_lua: false,
            rule_explanation: format!(
              "Unsafe {}% max cooling fan on Hardened Steel for warp-prone {} (causes severe warping & layer delamination; Brass is {}%)",
              fan_hs, mat_type, fan_brass
            ),
          });
          conflicts.push(ExternalConflict {
            param_key: format!("filament:{}:fan_max_speed_HS", name),
            param_label: format!("{} — Max Cooling Fan (HS)", name),
            base_value: format!("{}% ({} Safe Max)", fan_brass, mat_type),
            expected_derived_value: format!("{}% (Matches Brass Cooling Schedule)", fan_brass),
            actual_external_value: format!("{}% (Warping Hazard)", fan_hs),
            modifying_rule_id: "Rig Hardware Add-Ons & Cooling Schedule Rule".to_string(),
            source_relative_path: rel_path.clone(),
            json_field_key: "fan_max_speed_HS".to_string(),
            clean_raw_value: fan_brass.to_string(),
            disk_raw_value: fan_hs.to_string(),
          });
        }
      }
    }

    let color_hex = slot_colors_from_conf
      .get(idx % slot_colors_from_conf.len())
      .cloned()
      .unwrap_or_else(|| "#06B6D4".to_string());

    let lower_name = name.to_lowercase();
    let fc = c.detect_finish_from_texts(&name, &raw_inherits, &raw_mat_type, &mat_type);
    let finish_type = fc.code.clone();

    let is_abrasive =
      crate::models::FilamentSpool::is_abrasive_material_or_finish(&mat_type, &finish_type);
    let required_nozzle_hrc: u32 = if is_abrasive {
      c.hardware_limits.abrasive_required_hrc
    } else {
      extract_str(f_val, "required_nozzle_HRC")
        .and_then(|s| s.parse().ok())
        .unwrap_or(c.hardware_limits.non_abrasive_required_hrc)
    };

    let opacity = fc.default_opacity;
    let pigment_stickiness = if color_hex == "#E10600" && fc.default_pigment_stickiness < 1.25 {
      1.25
    } else {
      fc.default_pigment_stickiness
    };

    let vendor = if is_oc_managed_filament {
      c.detect_brand_from_text(&name).to_string()
    } else {
      extract_str(f_val, "filament_vendor")
        .or_else(|| base_sys.and_then(|b| extract_str(b, "filament_vendor")))
        .unwrap_or_else(|| "Anycubic".to_string())
    };

    let active_rig_noz = machines
      .iter()
      .find(|m| m.id == active_machine_id)
      .or_else(|| machines.first())
      .map(|m| m.nozzle_type.as_str())
      .unwrap_or("hardened_steel");
    let detected_spool_noz = if is_oc_managed_filament {
      let noz_cfg = c.lookup_nozzle(&name);
      if noz_cfg.id == "orca_hardened_steel" && !lower_name.contains("hardened") {
        active_rig_noz.to_string()
      } else if noz_cfg.id == "orca_hardened_steel" {
        "hardened_steel".to_string()
      } else {
        noz_cfg.id.clone()
      }
    } else {
      active_rig_noz.to_string()
    };

    let tuned_for_nozzle_type = if is_oc_managed_filament {
      detected_spool_noz.clone()
    } else if explicit_hs_opt.is_some() {
      "hardened_steel".to_string()
    } else if is_standalone_base_file {
      "brass".to_string()
    } else {
      "hardened_steel".to_string()
    };

    let poly_cfg = c.lookup_polymer(&mat_type);
    let (dry_c, dry_hr) = (poly_cfg.default_dry_temp_c, poly_cfg.default_dry_time_hr);
    let default_fan = poly_cfg.default_fan_pct;
    let disk_fan_pct = if poly_cfg.is_copolyester() {
      extract_str(f_val, "fan_min_speed_HS")
        .or_else(|| extract_str(f_val, "fan_min_speed"))
        .or_else(|| extract_str(f_val, "fan_max_speed"))
    } else {
      extract_str(f_val, "fan_max_speed_HS")
        .or_else(|| extract_str(f_val, "fan_max_speed"))
    }
    .and_then(|s| s.parse::<i32>().ok())
    .unwrap_or(default_fan);

    let (mut final_brand, mut final_mat_type, mut final_finish_type) =
      (vendor, mat_type.clone(), finish_type);
    if let Some((nb, nm, nf)) = oc_notes_header {
      final_brand = nb;
      final_mat_type = nm;
      final_finish_type = nf;
    } else if is_oc_managed_filament {
      let cat = crate::catalog::load_merged_catalog();
      if let Some(exact_cat) = cat
        .filaments
        .iter()
        .find(|f| {
          FilamentSpool::default_oc_profile_name_with_brand(
            &f.brand,
            f.base_material_code(),
            &f.default_finish,
            &detected_spool_noz,
          ) == name
        })
        .or_else(|| {
          cat.filaments.iter().find(|f| {
            FilamentSpool::default_oc_profile_name_with_brand(
              &final_brand,
              f.base_material_code(),
              &final_finish_type,
              &detected_spool_noz,
            ) == name
          })
        })
      {
        if exact_cat.brand.eq_ignore_ascii_case(&final_brand) {
          final_brand = exact_cat.brand.clone();
          final_finish_type = exact_cat.default_finish.clone();
        }
        final_mat_type = exact_cat.base_material_code().to_string();
      }
    }

    let mut sp = FilamentSpool {
      id: format!("disk_spool_{}", idx + 1),
      name,
      brand: final_brand,
      inherits: resolved_inherits_name,
      material_type: final_mat_type,
      nozzle_type: detected_spool_noz.clone(),
      tuned_for_nozzle_type,
      required_nozzle_hrc,
      color_hex,
      color_name: format!("Slot #{}", idx + 1),
      brass_base_temp: sys_brass_temp,
      hs_base_temp: expected_hs_temp,
      base_print_temp: base_nozzle_temp,
      print_temp: disk_nozzle_temp,
      base_bed_temp,
      bed_temp: disk_bed_temp,
      flow_ratio,
      pressure_advance,
      max_volumetric_speed: max_vol,
      fan_speed_percent: disk_fan_pct,
      remaining_grams: 850,
      is_loaded: idx < 8,
      finish_type: final_finish_type,
      opacity,
      pigment_stickiness,
      drying_temp_c: dry_c,
      drying_time_hr: dry_hr,
      is_rfid_synced: true,
      deltas_from_base: deltas,
      raw_disk_json: Some(raw_text.clone()),
    };
    if is_oc_managed_filament {
      let saved_name = sp.name.clone();
      let saved_brand = sp.brand.clone();
      let saved_color = sp.color_hex.clone();
      let saved_mat = sp.material_type.clone();
      let saved_fin = sp.finish_type.clone();
      let saved_shore = if saved_fin.eq_ignore_ascii_case("Foaming") {
        Some(sp.effective_foaming_shore_a())
      } else {
        None
      };
      sp.apply_material_change(&saved_mat, &detected_spool_noz);
      sp.brand = saved_brand;
      sp.apply_finish_change(&saved_fin, &detected_spool_noz);
      if let Some(shore) = saved_shore {
        if sp.is_foaming_tpu() {
          sp.apply_foaming_shore_hardness(shore, &detected_spool_noz);
        }
      }
      sp.name = saved_name;
      sp.color_hex = saved_color;
      if let Some(rig_ref) = machines
        .iter()
        .find(|m| m.id == active_machine_id)
        .or_else(|| machines.first())
      {
        sp.clamp_to_machine_limits(&rig_ref.printer_model);
      }
      sp.refresh_thermal_deltas(&detected_spool_noz);
    }
    filaments.push(sp);
  }

  // Include any system filaments referenced in `slot_filament_names_from_conf` (e.g. `Anycubic TPU @Anycubic Kobra S1 0.4 nozzle`
  // or `Anycubic PETG-CF @Anycubic Kobra S1 0.4 nozzle`) that don't have a separate user override file,
  // and order the leading slots to match `AnycubicSlicerNext.conf` 1-to-1 so `flush_volumes_matrix` aligns with Slots #1..#N!
  // If an `OC -` spool for that polymer already exists on disk (or the active machine is an `OC -` rig),
  // bind the slot to the `OC -` spool rather than loading a raw system default name!
  let active_rig_for_slots = machines
    .iter()
    .find(|m| m.id == active_machine_id)
    .or_else(|| machines.first())
    .cloned()
    .unwrap_or_else(MachineRig::kobra_s1_hardened_steel_png);
  let is_oc_active_machine = active_machine_name_from_conf.starts_with("OC -")
    || active_machine_name_from_conf.starts_with("OC:")
    || filaments
      .iter()
      .any(|f| f.name.starts_with("OC -") || f.name.starts_with("OC:"));
  for slot_idx in 0..slot_filament_names_from_conf.len() {
    let slot_fname = slot_filament_names_from_conf[slot_idx].clone();
    if !filaments.iter().any(|f| f.name == slot_fname) {
      let c = crate::constants::constants();
      let sys_val = system_filaments.get(&slot_fname);
      let disk_fil_type = sys_val.and_then(|b| extract_str(b, "filament_type"));
      let mat_type =
        c.detect_polymer_from_profile_texts(&slot_fname, disk_fil_type.as_deref(), None);
      let slot_canon = FilamentSpool::canonical_polymer_key(&mat_type);
      // Check if an `OC -` spool of this polymer already exists in `filaments` (e.g. `OC - PLA-CF • 0.4 Hardened` or `OC - Anycubic PLA-CF • 0.4 Hardened`)
      if let Some(existing_oc_idx) = filaments.iter().position(|f| {
        (f.name.starts_with("OC -") || f.name.starts_with("OC:"))
          && FilamentSpool::canonical_polymer_key(&f.material_type) == slot_canon
          && !slot_filament_names_from_conf[..slot_idx]
            .iter()
            .any(|prev| prev == &f.name)
      }) {
        if slot_fname.to_lowercase().starts_with("anycubic ")
          && filaments[existing_oc_idx].brand == "Generic"
        {
          filaments[existing_oc_idx]
            .apply_brand_change("Anycubic", &active_rig_for_slots.nozzle_type);
        }
        slot_filament_names_from_conf[slot_idx] = filaments[existing_oc_idx].name.clone();
        continue;
      }

      if is_oc_active_machine && slot_fname.contains("@Anycubic") {
        let cat = crate::catalog::load_merged_catalog();
        if let Some(cat_entry) = cat
          .filaments
          .iter()
          .find(|f| {
            f.brand.eq_ignore_ascii_case("Anycubic") && f.code.eq_ignore_ascii_case(&mat_type)
          })
          .or_else(|| {
            cat
              .filaments
              .iter()
              .find(|f| f.code.eq_ignore_ascii_case(&mat_type))
          })
        {
          let mut oc_sp = FilamentSpool::from_catalog_entry(
            slot_idx + 1,
            cat_entry,
            &active_rig_for_slots.nozzle_type,
          );
          if let Some(col) = slot_colors_from_conf.get(slot_idx % slot_colors_from_conf.len()) {
            oc_sp.color_hex = col.clone();
          }
          oc_sp.color_name = format!("Slot #{}", slot_idx + 1);
          oc_sp.clamp_to_machine_limits(&active_rig_for_slots.printer_model);
          oc_sp.refresh_thermal_deltas(&active_rig_for_slots.nozzle_type);
          slot_filament_names_from_conf[slot_idx] = oc_sp.name.clone();
          filaments.push(oc_sp);
          continue;
        }
      }

      let slot_poly = c.lookup_polymer(&mat_type);
      let sys_brass = sys_val
        .and_then(|b| {
          extract_str(b, "nozzle_temperature_BRASS")
            .or_else(|| extract_str(b, "nozzle_temperature"))
        })
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(slot_poly.default_brass_nozzle_c);
      let base_temp = sys_val
        .and_then(|b| {
          extract_str(b, "nozzle_temperature_HS").or_else(|| extract_str(b, "nozzle_temperature"))
        })
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(sys_brass + 5);
      let base_bed = sys_val
        .and_then(|b| {
          extract_str(b, "textured_plate_temp").or_else(|| extract_str(b, "hot_plate_temp"))
        })
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(slot_poly.default_bed_c);
      let color_hex = slot_colors_from_conf
        .get(slot_idx % slot_colors_from_conf.len())
        .cloned()
        .unwrap_or_else(|| "#75787B".to_string());
      let slot_fc = c.detect_finish_from_texts(&slot_fname, "", &mat_type, &mat_type);
      let slot_fin = slot_fc.code.clone();
      let (dry_c, dry_hr) = (slot_poly.default_dry_temp_c, slot_poly.default_dry_time_hr);
      let is_slot_abrasive = FilamentSpool::is_abrasive_material_or_finish(&mat_type, &slot_fin);
      filaments.push(FilamentSpool {
        id: format!("disk_sys_spool_{}", slot_idx + 1),
        name: slot_fname.clone(),
        brand: "Anycubic".to_string(),
        inherits: slot_fname.clone(),
        material_type: mat_type.clone(),
        nozzle_type: "hardened_steel".to_string(),
        tuned_for_nozzle_type: "any".to_string(),
        required_nozzle_hrc: if is_slot_abrasive {
          c.hardware_limits.abrasive_required_hrc
        } else {
          c.hardware_limits.non_abrasive_required_hrc
        },
        color_hex: color_hex.clone(),
        color_name: format!("Slot #{}", slot_idx + 1),
        brass_base_temp: sys_brass,
        hs_base_temp: base_temp,
        base_print_temp: base_temp,
        print_temp: base_temp,
        base_bed_temp: base_bed,
        bed_temp: base_bed,
        flow_ratio: slot_poly.default_flow_ratio,
        pressure_advance: slot_poly.default_pressure_advance,
        max_volumetric_speed: slot_poly.default_max_volumetric_speed,
        fan_speed_percent: slot_poly.default_fan_pct,
        remaining_grams: 850,
        is_loaded: true,
        finish_type: slot_fin,
        opacity: slot_fc.default_opacity,
        pigment_stickiness: if color_hex == "#E10600" && slot_fc.default_pigment_stickiness < 1.25 {
          1.25
        } else {
          slot_fc.default_pigment_stickiness
        },
        drying_temp_c: dry_c,
        drying_time_hr: dry_hr,
        is_rfid_synced: true,
        deltas_from_base: Vec::new(),
        raw_disk_json: sys_val.and_then(|v| serde_json::to_string_pretty(v).ok()),
      });
    }
  }

  // Build the ordered `filaments` list so every slot in `slot_filament_names_from_conf` gets its own
  // `FilamentSpool` entry (cloning when multiple ACE Pro slots reference the same filament preset name),
  // followed by any remaining disk profiles not referenced in `slot_filament_names_from_conf`.
  let mut ordered_filaments = Vec::new();
  let mut used_indices = std::collections::HashSet::new();
  for (slot_idx, slot_fname) in slot_filament_names_from_conf.iter().enumerate() {
    if let Some(unused_pos) = filaments
      .iter()
      .enumerate()
      .find(|(idx, f)| !used_indices.contains(idx) && &f.name == slot_fname)
      .map(|(idx, _)| idx)
    {
      used_indices.insert(unused_pos);
      let mut sp = filaments[unused_pos].clone();
      sp.id = format!("disk_spool_{}", slot_idx + 1);
      ordered_filaments.push(sp);
    } else if let Some(template_sp) = filaments.iter().find(|f| &f.name == slot_fname) {
      let mut sp = template_sp.clone();
      sp.id = format!("disk_spool_{}", slot_idx + 1);
      ordered_filaments.push(sp);
    }
  }
  let mut extra_filaments: Vec<FilamentSpool> = filaments
    .into_iter()
    .enumerate()
    .filter(|(idx, _)| !used_indices.contains(idx))
    .map(|(_, f)| f)
    .collect();
  extra_filaments.sort_by_key(|s| {
    if s.name.contains("png") || s.name.contains("hotbed") {
      100
    } else if s.name.contains("CHCKX") || s.name.contains("FLASHFORGE") {
      101
    } else {
      102
    }
  });
  ordered_filaments.extend(extra_filaments);
  let mut filaments = ordered_filaments;
  // Guarantee unique sequential spool IDs across both conf-bound slots and reserve/extra spools
  // so UI edits (`on_update_spool`) and export maps never collide on `spool.id`.
  for (i, sp) in filaments.iter_mut().enumerate() {
    sp.id = format!("disk_spool_{}", i + 1);
  }

  // Assign exact slot colors and slot labels for the leading slots from `AnycubicSlicerNext.conf`
  for (i, sp) in filaments.iter_mut().enumerate() {
    if let Some(col) = slot_colors_from_conf.get(i) {
      sp.color_hex = col.clone();
      sp.pigment_stickiness =
        if sp.finish_type.contains("Carbon") || sp.material_type.contains("-CF") {
          1.15
        } else if col == "#E10600" {
          1.25
        } else {
          1.00
        };
    }
    sp.color_name = format!("Slot #{}", i + 1);
    sp.is_loaded = i < 8;
  }

  // 3. Reconstruct Process Profiles & Ensure High Quality, Standard, and High Speed Tiers Exist
  let mut processes = Vec::new();
  let default_oc_procs = ProcessProfile::get_default_processes();
  for (idx, (rel_path, p_val)) in user_process_files.iter().enumerate() {
    let raw_name = extract_str(p_val, "name").unwrap_or_else(|| format!("Process #{}", idx + 1));
    let name = raw_name.replace(": ", " - ").replace(':', "-");
    let inherits = extract_str(p_val, "inherits").unwrap_or_default();
    let print_seq = extract_str(p_val, "print_sequence").unwrap_or_else(|| "by layer".to_string());
    let wall_gen = extract_str(p_val, "wall_generator").unwrap_or_else(|| "classic".to_string());

    if name.contains("png") && (print_seq != "by layer" || wall_gen != "classic") {
      conflicts.push(ExternalConflict {
        param_key: format!("process:{}:wall_and_sequence", name),
        param_label: format!("Process '{}' (wall_generator & print_sequence)", name),
        base_value: "classic / by layer (System Base)".to_string(),
        expected_derived_value: "classic / by layer".to_string(),
        actual_external_value: format!("{} / {}", wall_gen, print_seq),
        modifying_rule_id: "Process Profile Override on Disk".to_string(),
        source_relative_path: rel_path.clone(),
        json_field_key: "wall_generator,print_sequence".to_string(),
        clean_raw_value: "classic,by layer".to_string(),
        disk_raw_value: format!("{},{}", wall_gen, print_seq),
      });
    }

    // If this is one of our generated `OC -` process profiles, restore its canonical baseline speeds/layer_height
    // so re-importing from disk never compounds speed reductions or loses `layer_height` stripped by AnycubicSlicerNext.
    if name.starts_with("OC -") {
      if let Some(canon) = default_oc_procs
        .iter()
        .find(|dp| dp.name == name || dp.name.split(" @").next() == name.split(" @").next())
      {
        let mut proc_prof = canon.clone();
        proc_prof.name = name;
        proc_prof.notes = proc_prof.generate_descriptive_notes();
        processes.push(proc_prof);
        continue;
      }
    }

    let combined_lower = format!("{} {}", name.to_lowercase(), inherits.to_lowercase());
    let inferred_lh = if combined_lower.contains("0.08mm") {
      0.08
    } else if combined_lower.contains("0.12mm") {
      0.12
    } else if combined_lower.contains("0.16mm") {
      0.16
    } else if combined_lower.contains("0.24mm") {
      0.24
    } else if combined_lower.contains("0.28mm") {
      0.28
    } else {
      0.20
    };
    let is_hq = combined_lower.contains("quality") || combined_lower.contains("fine");
    let is_hs = combined_lower.contains("speed")
      || combined_lower.contains("draft")
      || combined_lower.contains("fast");

    let mut proc_prof = ProcessProfile {
      id: format!("disk_proc_{}", idx + 1),
      name,
      inherits,
      layer_height: extract_str(p_val, "layer_height")
        .and_then(|s| s.parse().ok())
        .unwrap_or(inferred_lh),
      line_width: extract_str(p_val, "line_width")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if (inferred_lh - 0.28).abs() < 0.01 {
          0.44
        } else {
          0.42
        }),
      outer_wall_speed: extract_str(p_val, "outer_wall_speed")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if is_hq {
          60.0
        } else if is_hs {
          if (inferred_lh - 0.28).abs() < 0.01 {
            250.0
          } else {
            300.0
          }
        } else {
          200.0
        }),
      inner_wall_speed: extract_str(p_val, "inner_wall_speed")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if is_hq {
          150.0
        } else if is_hs {
          if (inferred_lh - 0.28).abs() < 0.01 {
            320.0
          } else {
            350.0
          }
        } else {
          300.0
        }),
      sparse_infill_speed: extract_str(p_val, "sparse_infill_speed")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if is_hq {
          if (inferred_lh - 0.12).abs() < 0.01 {
            200.0
          } else {
            250.0
          }
        } else if is_hs {
          if (inferred_lh - 0.28).abs() < 0.01 {
            320.0
          } else {
            350.0
          }
        } else {
          270.0
        }),
      initial_layer_speed: extract_str(p_val, "initial_layer_speed")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if is_hq {
          50.0
        } else if is_hs {
          60.0
        } else {
          50.0
        }),
      default_acceleration: extract_str(p_val, "default_acceleration")
        .and_then(|s| s.parse().ok())
        .unwrap_or(if is_hq {
          5000.0
        } else if is_hs {
          if (inferred_lh - 0.28).abs() < 0.01 {
            12000.0
          } else {
            15000.0
          }
        } else {
          10000.0
        }),
      print_sequence: print_seq,
      wall_generator: wall_gen,
      notes: String::new(),
    };
    let disk_proc_notes = extract_str(p_val, "notes").unwrap_or_default();
    if disk_proc_notes.trim().is_empty() || disk_proc_notes.contains("[OrcaSlicer WebConfig") {
      proc_prof.notes = proc_prof.generate_descriptive_notes();
    } else {
      proc_prof.notes = format!(
        "{}\n{}",
        disk_proc_notes.trim(),
        proc_prof.generate_descriptive_notes()
      );
    }
    processes.push(proc_prof);
  }

  // Ensure all 5 default OC process presets (0.20mm Standard, 0.20mm Quality, 0.20mm Speed, 0.12mm Quality, 0.28mm Speed) exist
  for def_proc in ProcessProfile::get_default_processes() {
    if !processes.iter().any(|p| p.name == def_proc.name) {
      processes.push(def_proc);
    }
  }

  // Order processes cleanly: High Quality -> Standard -> High Speed
  processes.sort_by_key(|p| match p.quality_tier() {
    "high_quality" => 0,
    "standard" => 1,
    "high_speed" => 2,
    _ => 3,
  });

  let active_process_id = processes
    .iter()
    .find(|p| !active_process_name_from_conf.is_empty() && p.name == active_process_name_from_conf)
    .or_else(|| processes.iter().find(|p| p.quality_tier() == "standard"))
    .or_else(|| processes.first())
    .map(|p| p.id.clone())
    .unwrap_or_else(|| "proc_020_std_png".to_string());

  // System Base Profile represents the shipped Anycubic Kobra S1 0.4mm Brass Nozzle baseline
  // imported from the OrcaSlicer catalog and merged with any scanned system/ota profiles on disk.
  let mut base_profile = OrcaProfile::get_stock_kobra_s1();
  base_profile.name = "Anycubic Kobra S1 0.4 nozzle (Shipped Brass System Base)".to_string();
  for sys_val in [
    system_machines.get("Anycubic Kobra S1 0.4 nozzle"),
    system_processes.get("0.20mm Standard @Anycubic Kobra S1 0.4 nozzle"),
    system_filaments.get("Anycubic PETG @Anycubic Kobra S1 0.4 nozzle"),
  ]
  .into_iter()
  .flatten()
  {
    if let Some(obj) = sys_val.as_object() {
      for (k, v) in obj {
        if k.ends_with("_gcode")
          || matches!(
            k.as_str(),
            "name"
              | "type"
              | "from"
              | "inherits"
              | "setting_id"
              | "filament_id"
              | "instantiation"
              | "compatible_printers_condition"
              | "compatible_prints_condition"
              | "compatible_prints"
              | "filament_ramming_parameters"
              | "small_area_infill_flow_compensation_model"
              | "adaptive_pressure_advance_model"
              | "head_wrap_detect_zone"
              | "bed_exclude_area"
              | "post_process"
              | "upward_compatible_machine"
              | "wiping_volumes_extruders"
              | "filament_notes"
          )
        {
          continue;
        }
        let is_nil = v.as_str().map(|s| s == "nil").unwrap_or(false)
          || v
            .as_array()
            .map(|a| a.is_empty() || a.iter().all(|x| x.as_str() == Some("nil")))
            .unwrap_or(false);
        if !is_nil {
          base_profile.values.insert(k.clone(), v.clone());
        }
      }
    }
  }
  base_profile.set_str("flush_multiplier", &format!("{:.2}", disk_flush_multiplier));

  // Run WebConfigStateSnapshot::sanitize() on the imported state so any `OC -` profiles on disk
  // with stale temperatures, cooling fans, or cross-polymer inheritance are automatically healed on import/reload.
  let mut snap = crate::models::WebConfigStateSnapshot {
    schema_version: crate::models::WEBCONFIG_APP_VERSION.to_string(),
    config_version: 1,
    orca_slicer_version: "2.2".to_string(),
    webconfig_app_version: crate::models::WEBCONFIG_APP_VERSION.to_string(),
    bound_filename: format!("AnycubicSlicerNext/user/{}/", user_folder_id),
    bound_path_hint: String::new(),
    detected_hardware_summary: String::new(),
    machines,
    active_machine_id,
    filaments,
    active_filament_type: "PETG".to_string(),
    processes,
    active_process_id,
    base_profile,
    rules: Vec::new(),
    conflicts,
    pending_updates: Vec::new(),
    flush_multiplier: disk_flush_multiplier,
    disk_flush_multiplier,
    disk_flush_matrix: disk_flush_matrix.clone(),
    disk_flush_slot_count,
    conf_relative_path: conf_relative_path.clone(),
    spoolman_url: "http://127.0.0.1:7912".to_string(),
    spoolman_inventory: Vec::new(),
    moonraker_enabled: false,
    moonraker_url: "http://192.168.1.100:7125".to_string(),
    active_moonraker_spool_id: None,
  };
  snap.sanitize();

  Ok(DirectoryImportSummary {
    user_folder_id,
    machines: snap.machines,
    active_machine_id: snap.active_machine_id,
    filaments: snap.filaments,
    processes: snap.processes,
    active_process_id: snap.active_process_id,
    base_profile: snap.base_profile,
    conflicts: snap.conflicts,
    total_files_scanned: entries.len(),
    disk_flush_matrix,
    disk_flush_slot_count,
    disk_flush_multiplier,
    conf_relative_path,
  })
}

/// Build a JSON summary of the actual raw `user/<id>/{machine,filament,process}/*.json` files on disk.
/// This reflects what is currently saved on the user's filesystem (and does NOT mirror our derived config until saved!).
pub fn build_user_disk_config_summary_json(entries: &[ScannedFileEntry]) -> String {
  let mut machine_files = Vec::new();
  let mut filament_files = Vec::new();
  let mut process_files = Vec::new();

  for entry in entries {
    if !entry.filename.ends_with(".json")
      || !entry.relative_path.starts_with("user/")
      || entry.relative_path.contains("user_backup")
    {
      continue;
    }
    let Ok(text) = std::str::from_utf8(&entry.bytes) else {
      continue;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
      continue;
    };

    let item = serde_json::json!({
      "disk_path": entry.relative_path,
      "contents": val,
    });

    if entry.relative_path.contains("/machine/") {
      machine_files.push(item);
    } else if entry.relative_path.contains("/filament/") {
      filament_files.push(item);
    } else if entry.relative_path.contains("/process/") {
      process_files.push(item);
    }
  }

  serde_json::to_string_pretty(&serde_json::json!({
    "source": "Actual Files on Disk (Does NOT auto-mirror until you click Save)",
    "user_machine_profiles_on_disk": machine_files,
    "user_filament_profiles_on_disk": filament_files,
    "user_process_profiles_on_disk": process_files,
  }))
  .unwrap_or_else(|_| "{}".to_string())
}

fn set_json_field_preserving_shape(
  map: &mut serde_json::Map<String, serde_json::Value>,
  key: &str,
  new_val: &str,
) {
  let is_arr = match map.get(key) {
    Some(serde_json::Value::Array(_)) => true,
    Some(_) => false,
    None => {
      key.starts_with("nozzle_temperature")
        || key.contains("_plate_temp")
        || key.starts_with("retraction_")
        || key.starts_with("filament_")
    }
  };
  if is_arr {
    map.insert(key.to_string(), serde_json::json!([new_val]));
  } else {
    map.insert(
      key.to_string(),
      serde_json::Value::String(new_val.to_string()),
    );
  }
}

/// Apply staged `PendingDiskUpdate` items (from "Keep Clean Rule Value" or Start-From-Scratch Wizard) to `entries`
/// and return the modified/created files to write back to disk.
pub fn apply_pending_updates_to_entries(
  entries: &mut Vec<ScannedFileEntry>,
  updates: &[PendingDiskUpdate],
) -> Vec<LocalFsSaveFileEntry> {
  let mut modified_paths: HashMap<String, String> = HashMap::new();

  for upd in updates {
    if upd.source_relative_path.is_empty() {
      continue;
    }
    let target_rel_path = crate::models::sanitize_user_relative_path(&upd.source_relative_path);

    if !entries.iter().any(|e| e.relative_path == target_rel_path) {
      let fname = target_rel_path
        .rsplit('/')
        .next()
        .unwrap_or("profile.json")
        .to_string();
      let initial_json = serde_json::to_string_pretty(&serde_json::json!({
        "from": "User",
        "name": fname.trim_end_matches(".json"),
        upd.json_field_key.clone(): [upd.new_clean_value.clone()],
      }))
      .unwrap_or_else(|_| "{}".to_string());
      entries.push(ScannedFileEntry {
        relative_path: target_rel_path.clone(),
        filename: fname,
        bytes: initial_json.as_bytes().to_vec(),
      });
    }

    if let Some(entry) = entries
      .iter_mut()
      .find(|e| e.relative_path == target_rel_path)
    {
      let Ok(raw_text) = std::str::from_utf8(&entry.bytes) else {
        continue;
      };
      let is_conf = entry.relative_path.ends_with(".conf");
      let cleaned_text = if is_conf {
        clean_conf_json(raw_text)
      } else {
        raw_text.to_string()
      };
      let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&cleaned_text) else {
        continue;
      };

      if is_conf {
        if upd.json_field_key == "flush_multiplier" {
          if let Some(app_map) = val.get_mut("app").and_then(|a| a.as_object_mut()) {
            let formatted = upd
              .new_clean_value
              .parse::<f64>()
              .map(|v| format!("{:.6}", v))
              .unwrap_or_else(|_| upd.new_clean_value.clone());
            app_map.insert(
              "flush_multiplier".to_string(),
              serde_json::Value::String(formatted),
            );
          }
        } else if upd.json_field_key == "flush_volumes_matrix" {
          if let Some(arr) = val
            .get_mut("anycubic_presets")
            .and_then(|a| a.as_array_mut())
          {
            for preset in arr.iter_mut() {
              let mach = preset
                .get("machine")
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string();
              if mach.contains("Kobra S1") {
                if let Some(pmap) = preset.as_object_mut() {
                  pmap.insert(
                    "flush_volumes_matrix".to_string(),
                    serde_json::Value::String(upd.new_clean_value.clone()),
                  );
                }
              }
            }
          }
        }
      } else if let Some(map) = val.as_object_mut() {
        if upd.json_field_key == "wall_generator,print_sequence" {
          let parts: Vec<&str> = upd.new_clean_value.split(',').collect();
          if parts.len() == 2 {
            set_json_field_preserving_shape(map, "wall_generator", parts[0].trim());
            set_json_field_preserving_shape(map, "print_sequence", parts[1].trim());
          }
        } else {
          set_json_field_preserving_shape(map, &upd.json_field_key, &upd.new_clean_value);
          if upd.json_field_key == "nozzle_temperature_HS"
            && map.contains_key("nozzle_temperature_initial_layer_HS")
          {
            set_json_field_preserving_shape(
              map,
              "nozzle_temperature_initial_layer_HS",
              &upd.new_clean_value,
            );
          }
          if upd.json_field_key == "textured_plate_temp" && map.contains_key("hot_plate_temp") {
            set_json_field_preserving_shape(map, "hot_plate_temp", &upd.new_clean_value);
          }
        }
      }

      if let Ok(pretty) = serde_json::to_string_pretty(&val) {
        entry.bytes = pretty.as_bytes().to_vec();
        modified_paths.insert(entry.relative_path.clone(), pretty);
      }
    }
  }

  let mut out: Vec<LocalFsSaveFileEntry> = modified_paths
    .into_iter()
    .map(|(relative_path, content)| LocalFsSaveFileEntry {
      relative_path,
      content,
    })
    .collect();
  out.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
  out
}

/// Synchronizes all live `filaments` (including newly added `OC:` spools), `machines`, `processes`,
/// `AnycubicSlicerNext.conf` active slot bindings, and staged `PendingDiskUpdate`s into `entries`,
/// returning all new or modified `LocalFsSaveFileEntry` items for direct disk save or `.zip` export.
pub fn sync_live_state_to_entries(
  entries: &mut Vec<ScannedFileEntry>,
  machines: &[MachineRig],
  active_machine_id: &str,
  filaments: &[FilamentSpool],
  processes: &[ProcessProfile],
  active_process_id: &str,
  flush_matrix: &[String],
  flush_multiplier: f64,
  conf_relative_path: &str,
  pending_updates: &[PendingDiskUpdate],
  derived_overrides: &serde_json::Map<String, serde_json::Value>,
) -> crate::fs_access::LocalFsSyncPlan {
  sync_live_state_to_entries_with_process_overrides(
    entries,
    machines,
    active_machine_id,
    filaments,
    processes,
    active_process_id,
    flush_matrix,
    flush_multiplier,
    conf_relative_path,
    pending_updates,
    derived_overrides,
    &HashMap::new(),
  )
}

/// Same as [`sync_live_state_to_entries`], but each `ProcessProfile` `.json` is generated from its own
/// independently evaluated Lua stack (`per_process_overrides[process.id]`), so Process-Tier-scoped rules
/// only land in the matching exported presets. Machine & Filament files use `derived_overrides`.
///
/// Returns a [`crate::fs_access::LocalFsSyncPlan`] whose `deletions` list the stale WebConfig-managed
/// `OC -` preset files pruned from `entries` (e.g. `OC - PETG • 0.4 Hardened.json` left over after the
/// rig's nozzle changed) so the caller can have the local-slicer server delete them from disk —
/// otherwise the slicer keeps listing both the old and the new presets.
#[allow(clippy::too_many_arguments)]
pub fn sync_live_state_to_entries_with_process_overrides(
  entries: &mut Vec<ScannedFileEntry>,
  machines: &[MachineRig],
  active_machine_id: &str,
  filaments: &[FilamentSpool],
  processes: &[ProcessProfile],
  active_process_id: &str,
  flush_matrix: &[String],
  flush_multiplier: f64,
  conf_relative_path: &str,
  pending_updates: &[PendingDiskUpdate],
  derived_overrides: &serde_json::Map<String, serde_json::Value>,
  per_process_overrides: &HashMap<String, serde_json::Map<String, serde_json::Value>>,
) -> crate::fs_access::LocalFsSyncPlan {
  sync_live_state_to_entries_with_precomputed_filaments(
    entries,
    machines,
    active_machine_id,
    filaments,
    processes,
    active_process_id,
    flush_matrix,
    flush_multiplier,
    conf_relative_path,
    pending_updates,
    derived_overrides,
    per_process_overrides,
    None,
  )
}

#[allow(clippy::too_many_arguments)]
pub fn sync_live_state_to_entries_with_precomputed_filaments(
  entries: &mut Vec<ScannedFileEntry>,
  machines: &[MachineRig],
  active_machine_id: &str,
  filaments: &[FilamentSpool],
  processes: &[ProcessProfile],
  active_process_id: &str,
  flush_matrix: &[String],
  flush_multiplier: f64,
  conf_relative_path: &str,
  pending_updates: &[PendingDiskUpdate],
  derived_overrides: &serde_json::Map<String, serde_json::Value>,
  per_process_overrides: &HashMap<String, serde_json::Map<String, serde_json::Value>>,
  precomputed_filament_jsons: Option<&HashMap<String, String>>,
) -> crate::fs_access::LocalFsSyncPlan {
  let mut modified_map: HashMap<String, String> = HashMap::new();
  let mut deletions: Vec<String> = Vec::new();

  // 1. Detect user_folder_id from `AnycubicSlicerNext.conf` (`app.preset_folder`) or existing
  // `user/<id>/...` directory entries, preferring non-"default" account folders (e.g. "434139").
  let mut user_folder_id = "default".to_string();
  for entry in entries.iter() {
    if entry.filename.ends_with(".conf") {
      let text = String::from_utf8_lossy(&entry.bytes);
      let json_part = text.split("# MD5").next().unwrap_or(&text).trim();
      if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_part) {
        if let Some(pf) = val
          .get("app")
          .and_then(|a| a.get("preset_folder"))
          .and_then(|v| v.as_str())
          .map(|s| s.trim())
        {
          if !pf.is_empty() && pf != "default" {
            user_folder_id = pf.to_string();
            break;
          }
        }
      }
    }
  }
  if user_folder_id == "default" {
    for entry in entries.iter() {
      let rel = entry.relative_path.replace('\\', "/");
      if let Some(after_user) = rel.strip_prefix("user/") {
        if let Some((seg, _rest)) = after_user.split_once('/') {
          if !seg.is_empty() {
            user_folder_id = seg.to_string();
            if seg != "default" {
              break;
            }
          }
        }
      }
    }
  }

  let active_rig = machines
    .iter()
    .find(|m| m.id == active_machine_id)
    .or_else(|| machines.first())
    .cloned()
    .unwrap_or_else(MachineRig::kobra_s1_hardened_steel_png);

  // Heal any existing `user/` `.json` entry paths that contain `:` or extra `/` inside the profile name
  for entry in entries.iter_mut() {
    if entry.relative_path.starts_with("user/") && entry.relative_path.ends_with(".json") {
      let healed_rel = crate::models::sanitize_user_relative_path(&entry.relative_path);
      if healed_rel != entry.relative_path {
        if let Some((_, clean_fname)) = healed_rel.rsplit_once('/') {
          entry.filename = clean_fname.to_string();
        }
        entry.relative_path = healed_rel;
      }
    }
  }

  // 2. Prune stale WebConfig-managed `OC -` preset entries (machines, processes, and filaments)
  // whose names no longer match the live state — e.g. `OC - Kobra S1 • 0.4 Hardened.json` after the
  // rig's nozzle was switched to Diamondback (renaming every preset). Without this, the slicer keeps
  // listing both the old and the new presets. Non-OC (user/slicer-created) presets are never touched.
  let valid_machine_fnames: std::collections::HashSet<String> = machines
    .iter()
    .map(|r| crate::models::sanitize_profile_filename(&r.name))
    .collect();
  let valid_proc_fnames: std::collections::HashSet<String> = processes
    .iter()
    .map(|p| crate::models::sanitize_profile_filename(&p.name))
    .collect();
  let valid_filament_fnames: std::collections::HashSet<String> = filaments
    .iter()
    .map(|s| crate::models::sanitize_profile_filename(&s.format_concise_title_for_rig(&active_rig)))
    .collect();
  let mut pruned_oc_machine_names: Vec<String> = Vec::new();
  entries.retain(|e| {
    let rel = e.relative_path.replace('\\', "/");
    let is_oc_preset = rel.starts_with("user/")
      && !rel.contains("/base/")
      && e.filename.starts_with("OC")
      && e.filename.ends_with(".json")
      && (rel.contains("/machine/") || rel.contains("/process/") || rel.contains("/filament/"));
    if !is_oc_preset {
      return true;
    }
    let valid = if rel.contains("/machine/") {
      &valid_machine_fnames
    } else if rel.contains("/process/") {
      &valid_proc_fnames
    } else {
      &valid_filament_fnames
    };
    if valid.contains(&e.filename) {
      return true;
    }
    if rel.contains("/machine/") {
      pruned_oc_machine_names.push(e.filename.trim_end_matches(".json").to_string());
    }
    deletions.push(rel);
    false
  });

  // 3. Ensure every MachineRig in `machines` has an up-to-date file in `user/<user_folder_id>/machine/`
  // Always use `build_machine_preset_json_with_overrides(rig, Some(derived_overrides))` so the standalone
  // machine `.json` file on disk is 100% identical to the machine parameters embedded in `.3mf`
  // `Metadata/project_settings.config`.
  for rig in machines {
    let fname = crate::models::sanitize_profile_filename(&rig.name);
    let rel_path = format!("user/{}/machine/{}", user_folder_id, fname);
    let machine_json =
      crate::threemf::build_machine_preset_json_with_overrides(rig, Some(derived_overrides));

    if let Some(existing) = entries.iter_mut().find(|e| {
      e.relative_path == rel_path || (e.relative_path.starts_with("user/") && e.filename == fname)
    }) {
      existing.relative_path = rel_path.clone();
      existing.filename = fname;
      existing.bytes = machine_json.as_bytes().to_vec();
      modified_map.insert(existing.relative_path.clone(), machine_json);
    } else {
      entries.push(ScannedFileEntry {
        relative_path: rel_path.clone(),
        filename: fname,
        bytes: machine_json.as_bytes().to_vec(),
      });
      modified_map.insert(rel_path, machine_json);
    }
  }

  // 4. Ensure every ProcessProfile in `processes` has a file in `user/<user_folder_id>/process/`
  // (stale `OC` process files from earlier naming conventions were pruned in step 2)

  for proc in processes {
    let fname = crate::models::sanitize_profile_filename(&proc.name);
    let rel_path = format!("user/{}/process/{}", user_folder_id, fname);
    let proc_overrides = per_process_overrides
      .get(&proc.id)
      .unwrap_or(derived_overrides);
    let proc_json = crate::threemf::build_process_preset_json(proc, &active_rig, proc_overrides);

    if let Some(existing) = entries.iter_mut().find(|e| {
      e.relative_path == rel_path || (e.relative_path.starts_with("user/") && e.filename == fname)
    }) {
      if !proc.id.starts_with("disk_") || existing.bytes != proc_json.as_bytes() {
        existing.bytes = proc_json.as_bytes().to_vec();
        modified_map.insert(existing.relative_path.clone(), proc_json);
      }
    } else {
      entries.push(ScannedFileEntry {
        relative_path: rel_path.clone(),
        filename: fname,
        bytes: proc_json.as_bytes().to_vec(),
      });
      modified_map.insert(rel_path, proc_json);
    }
  }

  // 5. Synchronize all `filaments` (including newly added `OC:` spools and edited spools)
  // into `user/<user_folder_id>/filament/<sanitized_name>.json`.
  // Crucially, this delegates directly to `export_standalone_filament_json_with_overrides`
  // (which shares `resolve_spool_orca_filament_map_with_rig_and_overrides` with `.3mf` export)
  // and iterates in slot order so the last slot with a given `format_concise_title()` ID wins,
  // matching `canonical_by_id` in `build_project_settings_config_json` so
  // `profile_print_params_same(it->config, cfg)` in OrcaSlicer/AnycubicSlicerNext is guaranteed true.
  for spool in filaments {
    let export_title = spool.format_concise_title_for_rig(&active_rig);
    let fname = crate::models::sanitize_profile_filename(&export_title);
    let default_rel_path = format!("user/{}/filament/{}", user_folder_id, fname);
    let fil_json = precomputed_filament_jsons
      .and_then(|m| {
        m.get(&export_title)
          .or_else(|| m.get(&spool.id))
          .cloned()
      })
      .unwrap_or_else(|| {
        crate::threemf::export_standalone_filament_json_with_overrides(
          spool,
          &active_rig,
          derived_overrides,
        )
      });

    let mut matched_non_base = false;
    for existing in entries.iter_mut() {
      if existing.relative_path == default_rel_path
        || (existing.relative_path.starts_with("user/")
          && existing.relative_path.contains("/filament/")
          && existing.filename == fname)
      {
        if !existing.relative_path.contains("/base/") {
          matched_non_base = true;
          existing.relative_path = default_rel_path.clone();
        }
        if !spool.id.starts_with("disk_") || existing.bytes != fil_json.as_bytes() {
          existing.filename = fname.clone();
          existing.bytes = fil_json.as_bytes().to_vec();
          modified_map.insert(existing.relative_path.clone(), fil_json.clone());
        }
      }
    }
    if !matched_non_base {
      entries.push(ScannedFileEntry {
        relative_path: default_rel_path.clone(),
        filename: fname,
        bytes: fil_json.as_bytes().to_vec(),
      });
      modified_map.insert(default_rel_path, fil_json);
    }
  }

  // 6. Ensure `AnycubicSlicerNext.conf` exists and reflects active machine, process, AMS slots, colors, and flush matrix
  let conf_path = if conf_relative_path.trim().is_empty() {
    "AnycubicSlicerNext.conf".to_string()
  } else {
    conf_relative_path.to_string()
  };
  // Preserve all user-configured filament slots (up to 16, matching `filament`..`filament_15`)
  // in exact user order — never drop Reserve/external spools (e.g. TPU Air / TPU 95A) or
  // reorder ACE Pro slots (e.g. TPU for ACE) when more than 9 spools are present!
  let selected_slot_indices: Vec<usize> = (0..filaments.len().min(16)).collect();
  let active_slots: Vec<&FilamentSpool> = selected_slot_indices
    .iter()
    .map(|&i| &filaments[i])
    .collect();
  let active_proc_name = processes
    .iter()
    .find(|p| (p.layer_height - 0.20).abs() < 0.01 && p.quality_tier() == "standard")
    .or_else(|| processes.iter().find(|p| p.id == active_process_id))
    .or_else(|| processes.first())
    .map(|p| p.name.clone())
    .unwrap_or_else(|| "0.20mm Standard @Anycubic Kobra S1 0.4 nozzle".to_string());
  let full_n = filaments.len();
  let sliced_matrix: Vec<&String> = if selected_slot_indices.len() < full_n
    && flush_matrix.len() == full_n * full_n
  {
    let mut sub = Vec::with_capacity(selected_slot_indices.len() * selected_slot_indices.len());
    for &r in &selected_slot_indices {
      for &c in &selected_slot_indices {
        sub.push(&flush_matrix[r * full_n + c]);
      }
    }
    sub
  } else {
    flush_matrix.iter().collect()
  };
  let matrix_pipe = sliced_matrix
    .iter()
    .map(|v| {
      v.parse::<f64>()
        .map(|f| format!("{:.6}", f))
        .unwrap_or_else(|_| format!("{}.000000", v))
    })
    .collect::<Vec<_>>()
    .join("|");
  let colors_csv = active_slots
    .iter()
    .map(|s| s.color_hex.clone())
    .collect::<Vec<_>>()
    .join(",");

  if !entries.iter().any(|e| e.relative_path == conf_path) {
    let mut preset_obj = serde_json::Map::new();
    preset_obj.insert(
      "machine".to_string(),
      serde_json::Value::String(active_rig.name.clone()),
    );
    preset_obj.insert(
      "process".to_string(),
      serde_json::Value::String(active_proc_name),
    );
    for (idx, sp) in active_slots.iter().enumerate() {
      let key = if idx == 0 {
        "filament".to_string()
      } else {
        format!("filament_{:02}", idx)
      };
      preset_obj.insert(
        key,
        serde_json::Value::String(sp.format_concise_title_for_rig(&active_rig)),
      );
    }
    preset_obj.insert(
      "filament_colors".to_string(),
      serde_json::Value::String(colors_csv),
    );
    if !matrix_pipe.is_empty() {
      preset_obj.insert(
        "flush_volumes_matrix".to_string(),
        serde_json::Value::String(matrix_pipe),
      );
    }

    let conf_json = serde_json::to_string_pretty(&serde_json::json!({
      "app": {
        "preset_folder": user_folder_id,
        "version": "2.0.0.3",
        "flush_multiplier": format!("{:.6}", flush_multiplier)
      },
      "models": [{
        "model": active_rig.printer_model,
        "nozzle_diameter": active_rig.formatted_nozzle_diameter(),
        "vendor": "Anycubic"
      }],
      "presets": {
        "machine": active_rig.name
      },
      "anycubic_presets": [serde_json::Value::Object(preset_obj)]
    }))
    .unwrap_or_else(|_| "{}".to_string());

    let fname = conf_path
      .rsplit('/')
      .next()
      .unwrap_or("AnycubicSlicerNext.conf")
      .to_string();
    entries.push(ScannedFileEntry {
      relative_path: conf_path.clone(),
      filename: fname,
      bytes: conf_json.as_bytes().to_vec(),
    });
    modified_map.insert(conf_path, conf_json);
  } else if let Some(conf_entry) = entries.iter_mut().find(|e| e.relative_path == conf_path) {
    if let Ok(raw_text) = std::str::from_utf8(&conf_entry.bytes) {
      let cleaned_text = clean_conf_json(raw_text);
      if let Ok(mut conf_val) = serde_json::from_str::<serde_json::Value>(&cleaned_text) {
        if let Some(app_map) = conf_val.get_mut("app").and_then(|a| a.as_object_mut()) {
          app_map.insert(
            "flush_multiplier".to_string(),
            serde_json::Value::String(format!("{:.6}", flush_multiplier)),
          );
        }
        if let Some(presets_map) = conf_val.get_mut("presets").and_then(|p| p.as_object_mut()) {
          presets_map.insert(
            "machine".to_string(),
            serde_json::Value::String(active_rig.name.clone()),
          );
          presets_map.insert(
            "process".to_string(),
            serde_json::Value::String(active_proc_name.clone()),
          );
        }
        if let Some(arr) = conf_val
          .get_mut("anycubic_presets")
          .and_then(|a| a.as_array_mut())
        {
          // Drop rows bound to WebConfig-managed `OC -` machines that were just pruned (e.g. the
          // old `OC - Kobra S1 • 0.4 Hardened` rig after a nozzle switch), so the slicer stops
          // auto-selecting the deleted Hardened machine and its stale filament bindings.
          arr.retain(|p| {
            let mach = p
              .get("machine")
              .and_then(|m| m.as_str())
              .unwrap_or("")
              .to_string();
            !mach.contains(".3mf)") && !pruned_oc_machine_names.contains(&mach)
          });
          let update_preset_map = |pmap: &mut serde_json::Map<String, serde_json::Value>,
                                   target_machine: &str| {
            pmap.insert(
              "machine".to_string(),
              serde_json::Value::String(target_machine.to_string()),
            );
            pmap.insert(
              "process".to_string(),
              serde_json::Value::String(active_proc_name.clone()),
            );
            for (idx, sp) in active_slots.iter().enumerate() {
              let key = if idx == 0 {
                "filament".to_string()
              } else {
                format!("filament_{:02}", idx)
              };
              pmap.insert(
                key,
                serde_json::Value::String(sp.format_concise_title_for_rig(&active_rig)),
              );
            }
            for idx in active_slots.len()..16 {
              let key = if idx == 0 {
                "filament".to_string()
              } else {
                format!("filament_{:02}", idx)
              };
              pmap.remove(&key);
            }
            pmap.insert(
              "filament_colors".to_string(),
              serde_json::Value::String(colors_csv.clone()),
            );
            if !matrix_pipe.is_empty() {
              pmap.insert(
                "flush_volumes_matrix".to_string(),
                serde_json::Value::String(matrix_pipe.clone()),
              );
            }
          };

          let mut matched_active = false;
          for preset in arr.iter_mut() {
            let mach = preset
              .get("machine")
              .and_then(|m| m.as_str())
              .unwrap_or("")
              .to_string();
            if mach == active_rig.name {
              if let Some(pmap) = preset.as_object_mut() {
                update_preset_map(pmap, &active_rig.name);
                matched_active = true;
              }
            } else if mach.contains("Kobra S1") || mach.starts_with("OC") {
              if let Some(pmap) = preset.as_object_mut() {
                update_preset_map(pmap, &mach);
              }
            }
          }
          if !matched_active {
            let mut pmap = serde_json::Map::new();
            update_preset_map(&mut pmap, &active_rig.name);
            arr.push(serde_json::Value::Object(pmap));
          }
        }
        if let Ok(pretty) = serde_json::to_string_pretty(&conf_val) {
          conf_entry.bytes = pretty.as_bytes().to_vec();
          modified_map.insert(conf_path, pretty);
        }
      }
    }
  }

  // 7. Apply any staged `PendingDiskUpdate` items on top for non-OC user profiles
  // (Steps 3-5 already write the complete, authoritative JSON for all `OC -` machine, process, and filament presets!)
  let filtered_updates: Vec<PendingDiskUpdate> = pending_updates
    .iter()
    .filter(|upd| {
      if upd.json_field_key == "notes" || upd.json_field_key == "printer_notes" {
        return false;
      }
      let clean_rel = crate::models::sanitize_user_relative_path(&upd.source_relative_path);
      if clean_rel.contains("/machine/OC -")
        || clean_rel.contains("/process/OC -")
        || clean_rel.contains("/filament/OC -")
      {
        return false;
      }
      true
    })
    .cloned()
    .collect();
  for upd_file in apply_pending_updates_to_entries(entries, &filtered_updates) {
    modified_map.insert(upd_file.relative_path, upd_file.content);
  }

  // Never delete any preset path (or mirrored subpath under another `user/<id>/` folder) that is
  // being written in this same sync plan.
  let written_subpaths: std::collections::HashSet<String> = modified_map
    .keys()
    .filter_map(|p| {
      p.strip_prefix("user/")
        .and_then(|rest| rest.split_once('/'))
        .map(|(_, sub)| sub.to_string())
    })
    .collect();
  deletions.retain(|del| {
    if modified_map.contains_key(del) {
      return false;
    }
    if let Some((_, sub)) = del.strip_prefix("user/").and_then(|r| r.split_once('/')) {
      if written_subpaths.contains(sub) {
        return false;
      }
    }
    true
  });

  let mut out: Vec<LocalFsSaveFileEntry> = modified_map
    .into_iter()
    .map(|(relative_path, content)| LocalFsSaveFileEntry {
      relative_path,
      content,
    })
    .collect();
  out.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
  deletions.sort();
  deletions.dedup();
  crate::fs_access::LocalFsSyncPlan {
    files: out,
    deletions,
  }
}

/// Build a faithful in-memory snapshot of `/mnt/c/Users/drpng/AppData/Roaming/AnycubicSlicerNext`
/// for unit testing and quick verification
pub fn build_reference_anycubic_entries() -> Vec<ScannedFileEntry> {
  vec![
    ScannedFileEntry {
      relative_path: "AnycubicSlicerNext.conf".to_string(),
      filename: "AnycubicSlicerNext.conf".to_string(),
      bytes: br##"{
        "app": { "preset_folder": "434139", "version": "2.0.0.3", "flush_multiplier": "1.000000" },
        "models": [{ "model": "Anycubic Kobra S1", "nozzle_diameter": "0.4", "vendor": "Anycubic" }],
        "presets": { "machine": "Anycubic Kobra S1 0.4 nozzle - png" },
        "anycubic_presets": [{
          "machine": "Anycubic Kobra S1 0.4 nozzle - png",
          "process": "0.20mm Standard @AC KS1 - png",
          "filament": "CHCKX PETG PCTG @Anycubic Kobra S1 0.4 nozzle",
          "filament_01": "Anycubic TPU @Anycubic Kobra S1 0.4 nozzle",
          "filament_02": "FLASHFORGE PLA Carbon @Anycubic Kobra S1 0.4 nozzle",
          "filament_03": "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle - png",
          "filament_04": "Anycubic PETG - hotbed",
          "filament_05": "Anycubic PLA+ hotbed",
          "filament_colors": "#658946,#E10600,#AFAFAF,#75787B,#CDA077,#7841CE",
          "flush_volumes_matrix": "0.000000|255.000000|301.000000|138.000000|296.000000|185.000000|405.000000|0.000000|508.000000|402.000000|446.000000|311.000000|141.000000|277.000000|0.000000|131.000000|149.000000|183.000000|134.000000|251.000000|266.000000|0.000000|301.000000|177.000000|154.000000|227.000000|175.000000|162.000000|0.000000|167.000000|280.000000|256.000000|402.000000|275.000000|367.000000|0.000000"
        }]
      }
      # MD5 checksum ECE7CFFD5492599DE99B68BD041585FF"##
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "system/Anycubic/machine/Anycubic Kobra S1 0.4 nozzle.json".to_string(),
      filename: "Anycubic Kobra S1 0.4 nozzle.json".to_string(),
      bytes: br#"{
        "name": "Anycubic Kobra S1 0.4 nozzle",
        "nozzle_type": "brass",
        "retraction_length": ["0.8"],
        "retraction_speed": ["40"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "system/Anycubic/filament/Anycubic PETG @Anycubic Kobra S1 0.4 nozzle.json"
        .to_string(),
      filename: "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle.json".to_string(),
      bytes: br#"{
        "name": "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle",
        "filament_type": ["PETG"],
        "nozzle_temperature": ["230"],
        "textured_plate_temp": ["75"],
        "filament_flow_ratio": ["0.96"],
        "filament_max_volumetric_speed": ["12"],
        "pressure_advance": ["0.04"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "system/Anycubic/filament/Anycubic PLA+ @Anycubic Kobra S1 0.4 nozzle.json"
        .to_string(),
      filename: "Anycubic PLA+ @Anycubic Kobra S1 0.4 nozzle.json".to_string(),
      bytes: br#"{
        "name": "Anycubic PLA+ @Anycubic Kobra S1 0.4 nozzle",
        "filament_type": ["PLA"],
        "nozzle_temperature": ["205"],
        "nozzle_temperature_HS": ["220"],
        "textured_plate_temp": ["55"],
        "filament_flow_ratio": ["0.96"],
        "filament_max_volumetric_speed": ["15"],
        "pressure_advance": ["0.04"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "user/434139/machine/Anycubic Kobra S1 0.4 nozzle - png.json".to_string(),
      filename: "Anycubic Kobra S1 0.4 nozzle - png.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "Anycubic Kobra S1 0.4 nozzle",
        "name": "Anycubic Kobra S1 0.4 nozzle - png",
        "nozzle_type": "hardened_steel",
        "retraction_speed": ["35"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "user/434139/machine/Anycubic Kobra S1 -NewStartcode V4 -0.4n -Next.json"
        .to_string(),
      filename: "Anycubic Kobra S1 -NewStartcode V4 -0.4n -Next.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "Anycubic Kobra S1 0.4 nozzle",
        "name": "Anycubic Kobra S1 -NewStartcode V4 -0.4n -Next",
        "nozzle_type": "hardened_steel",
        "retraction_length": ["0.65"],
        "retraction_speed": ["70"],
        "retraction_distances_when_cut": ["18"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "user/434139/filament/Anycubic PETG - hotbed.json".to_string(),
      filename: "Anycubic PETG - hotbed.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle",
        "name": "Anycubic PETG - hotbed",
        "nozzle_temperature_HS": ["235"],
        "nozzle_temperature_initial_layer_HS": ["235"],
        "textured_plate_temp": ["82"],
        "textured_plate_temp_initial_layer": ["82"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "user/434139/filament/Anycubic PETG @Anycubic Kobra S1 0.4 nozzle - png.json"
        .to_string(),
      filename: "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle - png.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle",
        "name": "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle - png",
        "textured_plate_temp": ["80"],
        "textured_plate_temp_initial_layer": ["80"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "user/434139/filament/Anycubic PLA+ hotbed.json".to_string(),
      filename: "Anycubic PLA+ hotbed.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "Anycubic PLA+ @Anycubic Kobra S1 0.4 nozzle",
        "name": "Anycubic PLA+ hotbed",
        "nozzle_temperature_HS": ["230"],
        "nozzle_temperature_initial_layer_HS": ["230"],
        "textured_plate_temp": ["60"],
        "textured_plate_temp_initial_layer": ["60"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "user/434139/filament/base/CHCKX PETG PCTG @Anycubic Kobra S1 0.4 nozzle.json"
        .to_string(),
      filename: "CHCKX PETG PCTG @Anycubic Kobra S1 0.4 nozzle.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "",
        "name": "CHCKX PETG PCTG @Anycubic Kobra S1 0.4 nozzle",
        "filament_type": ["PETG"],
        "filament_vendor": ["CHCKX"],
        "nozzle_temperature": ["230"],
        "nozzle_temperature_BRASS": ["230"],
        "nozzle_temperature_HS": ["260"],
        "nozzle_temperature_range_low": ["250"],
        "textured_plate_temp": ["85"],
        "textured_plate_temp_initial_layer": ["80"],
        "filament_flow_ratio": ["0.96"],
        "pressure_advance": ["0.08"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path:
        "user/434139/filament/base/FLASHFORGE PLA Carbon @Anycubic Kobra S1 0.4 nozzle.json"
          .to_string(),
      filename: "FLASHFORGE PLA Carbon @Anycubic Kobra S1 0.4 nozzle.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "",
        "name": "FLASHFORGE PLA Carbon @Anycubic Kobra S1 0.4 nozzle",
        "filament_type": ["PLA"],
        "filament_vendor": ["FLASHFORGE"],
        "nozzle_temperature": ["205"],
        "textured_plate_temp": ["55"],
        "filament_flow_ratio": ["0.98"],
        "pressure_advance": ["0.035"],
        "required_nozzle_HRC": ["3"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path:
        "user/434139/filament/base/yxpoler ABS blue @Anycubic Kobra S1 0.4 nozzle.json"
          .to_string(),
      filename: "yxpoler ABS blue @Anycubic Kobra S1 0.4 nozzle.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "",
        "name": "yxpoler ABS blue @Anycubic Kobra S1 0.4 nozzle",
        "filament_type": ["ABS"],
        "filament_vendor": ["yxpoler"],
        "nozzle_temperature": ["250"],
        "nozzle_temperature_BRASS": ["260"],
        "nozzle_temperature_HS": ["260"],
        "nozzle_temperature_initial_layer_HS": ["265"],
        "textured_plate_temp": ["88"],
        "textured_plate_temp_initial_layer": ["90"],
        "fan_max_speed_BRASS": ["20"],
        "fan_max_speed_HS": ["80"],
        "filament_flow_ratio": ["0.93"],
        "pressure_advance": ["0.04"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "user/434139/filament/base/yxpoler PA @Anycubic Kobra S1 0.4 nozzle.json"
        .to_string(),
      filename: "yxpoler PA @Anycubic Kobra S1 0.4 nozzle.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "",
        "name": "yxpoler PA @Anycubic Kobra S1 0.4 nozzle",
        "filament_type": ["PA"],
        "filament_vendor": ["yxpoler"],
        "nozzle_temperature": ["250"],
        "nozzle_temperature_BRASS": ["260"],
        "nozzle_temperature_HS": ["275"],
        "nozzle_temperature_initial_layer_HS": ["270"],
        "textured_plate_temp": ["95"],
        "textured_plate_temp_initial_layer": ["95"],
        "fan_max_speed_BRASS": ["20"],
        "fan_max_speed_HS": ["80"],
        "filament_flow_ratio": ["0.93"],
        "pressure_advance": ["0.04"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "user/434139/filament/yxpoler PA @Anycubic Kobra S1 0.4 nozzle.json"
        .to_string(),
      filename: "yxpoler PA @Anycubic Kobra S1 0.4 nozzle.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "yxpoler ABS blue @Anycubic Kobra S1 0.4 nozzle",
        "name": "yxpoler Nylon blue PA6 @Anycubic Kobra S1 0.4 nozzle",
        "filament_type": ["PA"]
      }"#
        .to_vec(),
    },
    ScannedFileEntry {
      relative_path: "user/434139/process/0.20mm Standard @AC KS1 - png.json".to_string(),
      filename: "0.20mm Standard @AC KS1 - png.json".to_string(),
      bytes: br#"{
        "from": "User",
        "inherits": "0.20mm Standard @Anycubic Kobra S1 0.4 nozzle",
        "name": "0.20mm Standard @AC KS1 - png",
        "print_sequence": "by object",
        "wall_generator": "arachne"
      }"#
        .to_vec(),
    },
  ]
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_import_scanned_directory_detects_kobra_s1_hardened_nozzle_and_deltas() {
    let entries = build_reference_anycubic_entries();
    let summary = import_scanned_directory(&entries).unwrap();

    assert_eq!(summary.user_folder_id, "434139");
    assert_eq!(summary.machines.len(), 3);
    assert!(summary
      .machines
      .iter()
      .any(|m| m.name == "OC - Kobra S1 • 0.4 Hardened"));

    let active_rig = summary
      .machines
      .iter()
      .find(|m| m.id == summary.active_machine_id)
      .unwrap();
    assert_eq!(active_rig.name, "Anycubic Kobra S1 0.4 nozzle - png");
    assert_eq!(active_rig.nozzle_type, "hardened_steel");
    assert_eq!(active_rig.nozzle_material, "Hardened Steel");

    // Verify Anycubic PETG - hotbed was understood as +5°C HS nozzle rule (230 -> 235) and +7°C bed delta (75 -> 82)
    let petg_hotbed = summary
      .filaments
      .iter()
      .find(|f| f.name == "Anycubic PETG - hotbed")
      .unwrap();
    assert_eq!(petg_hotbed.base_print_temp, 230);
    assert_eq!(petg_hotbed.print_temp, 235);
    assert!(petg_hotbed
      .deltas_from_base
      .iter()
      .any(|d| d.param_key == "nozzle_temperature_HS" && d.reconstructed_by_lua));

    // Verify Anycubic PLA+ hotbed compares HS-to-HS (220°C System HS -> 230°C User HS), NOT against 205°C Brass
    let pla_plus_hotbed = summary
      .filaments
      .iter()
      .find(|f| f.name == "Anycubic PLA+ hotbed")
      .unwrap();
    assert_eq!(pla_plus_hotbed.base_print_temp, 220);
    assert_eq!(pla_plus_hotbed.print_temp, 230);

    // Verify machine retraction speed is compared against 40 mm/s (stock direct-drive standard), not 70 mm/s
    let v4_retract_conflict = summary
      .conflicts
      .iter()
      .find(|c| {
        c.param_key == "machine:retraction_speed (Anycubic Kobra S1 -NewStartcode V4 -0.4n -Next)"
      })
      .unwrap();
    assert_eq!(v4_retract_conflict.clean_raw_value, "40");
    assert_eq!(v4_retract_conflict.disk_raw_value, "70");

    // Verify all 3 Quality/Speed Toggle presets ("high_quality", "standard", "high_speed") exist
    assert!(summary
      .processes
      .iter()
      .any(|p| p.quality_tier() == "high_quality"));
    assert!(summary
      .processes
      .iter()
      .any(|p| p.quality_tier() == "standard"));
    assert!(summary
      .processes
      .iter()
      .any(|p| p.quality_tier() == "high_speed"));

    // Verify descriptive notes and concise titles for Machine and Process profiles (prefixed with OC - and without ACE8 or Windows-forbidden ':')
    assert_eq!(
      active_rig.format_concise_title(),
      "OC - Kobra S1 • 0.4 Hardened"
    );
    assert_eq!(
      active_rig.orca_machine_nozzle_type_and_hrc(),
      ("hardened_steel", 55)
    );
    assert!(active_rig
      .notes
      .contains("[OrcaSlicer WebConfig v0.1.0 — Machine]"));
    assert!(summary
      .processes
      .iter()
      .all(|p| p.notes.contains("[OrcaSlicer WebConfig v0.1.0 — Process")));

    // Verify standalone base profiles PCTG and PLA-CF have accurate computed values and zero false conflicts
    let pctg = summary
      .filaments
      .iter()
      .find(|f| f.name.contains("CHCKX PETG PCTG"))
      .unwrap();
    assert_eq!(pctg.material_type, "PCTG");
    assert_eq!(pctg.base_print_temp, 260);
    assert_eq!(pctg.print_temp, 260);
    assert_eq!(pctg.bed_temp, 85);
    assert_eq!(pctg.nozzle_type, "hardened_steel");
    assert!(pctg.deltas_from_base.is_empty());
    assert!(!summary
      .conflicts
      .iter()
      .any(|c| c.param_key.contains("CHCKX PETG PCTG")));

    let pla_cf = summary
      .filaments
      .iter()
      .find(|f| f.name.contains("FLASHFORGE PLA Carbon"))
      .unwrap();
    assert_eq!(pla_cf.material_type, "PLA-CF");
    assert_eq!(pla_cf.base_print_temp, 205);
    assert_eq!(pla_cf.print_temp, 210);
    assert_eq!(pla_cf.bed_temp, 55);
    assert_eq!(pla_cf.required_nozzle_hrc, 55);
    assert_eq!(pla_cf.nozzle_type, "hardened_steel");
    assert_eq!(pla_cf.deltas_from_base.len(), 1);
    assert_eq!(
      pla_cf.deltas_from_base[0].rule_badge_label(),
      "Rule: Thermal Conductivity & Nozzle"
    );
    assert!((pla_cf.pigment_stickiness - 1.15).abs() < 1e-4);
    assert_eq!(pla_cf.drying_temp_c, 45);
    assert!(!summary
      .conflicts
      .iter()
      .any(|c| c.param_key.contains("FLASHFORGE PLA Carbon")));

    // Verify PLA+ drying temp is 45°C (not 55°C) and recompute_for_nozzle never uses Hardened Steel values on Brass/Diamondback
    let mut pla_plus_clone = pla_plus_hotbed.clone();
    assert_eq!(pla_plus_clone.drying_temp_c, 45);
    assert_eq!(pla_plus_clone.brass_base_temp, 205);
    assert_eq!(pla_plus_clone.hs_base_temp, 220);
    pla_plus_clone.recompute_for_nozzle("brass");
    assert_eq!(pla_plus_clone.print_temp, 205);
    assert!(pla_plus_clone.compatibility_warning("brass", 0).is_some());
    pla_plus_clone.recompute_for_nozzle("diamondback");
    assert_eq!(pla_plus_clone.print_temp, 195);

    // Verify imported disk flushing volume matrix (6x6 = 36 cells) and flush_multiplier (1.0)
    assert_eq!(summary.disk_flush_slot_count, 6);
    assert_eq!(summary.disk_flush_matrix.len(), 36);
    assert_eq!(summary.disk_flush_matrix[1], "255");
    assert_eq!(summary.disk_flush_multiplier, 1.0);

    // Verify conflicts were flagged (e.g. retraction_speed = 35 vs 40, textured_plate_temp = 82 vs 80)
    assert!(!summary.conflicts.is_empty());

    // Verify Safety & Weird Value Validator catches all unsafe (Danger) and weird (Warning) items
    let active_rig = summary.machines.first().unwrap();
    let safety_warnings = crate::transformations::TransformationEngine::evaluate_safety_warnings(
      active_rig,
      &summary.filaments,
      &summary.base_profile,
      &summary.conflicts,
      &summary.disk_flush_matrix,
    );
    assert!(safety_warnings.iter().any(|w| {
      w.severity == crate::transformations::SafetySeverity::Danger
        && w
          .param_key
          .contains("Inherited Base Profile (Polymer Mismatch)")
    }));
    assert!(safety_warnings.iter().any(|w| {
      w.severity == crate::transformations::SafetySeverity::Danger
        && w.param_key.contains("Max Cooling Fan (HS)")
    }));
    assert!(safety_warnings.iter().any(|w| {
      w.severity == crate::transformations::SafetySeverity::Danger
        && w
          .param_key
          .contains("nozzle_temperature_BRASS vs range_low")
    }));
    assert!(safety_warnings.iter().any(|w| {
      w.severity == crate::transformations::SafetySeverity::Warning
        && w.param_key.contains("pressure_advance")
    }));
    assert!(safety_warnings.iter().any(|w| {
      w.severity == crate::transformations::SafetySeverity::Warning
        && w.param_key.contains("required_nozzle_HRC (On Disk)")
    }));

    // Verify ZIP backup contains all scanned files and round-trips through extract_directory_backup_zip
    let backup_zip = build_directory_backup_zip(&entries);
    assert_eq!(&backup_zip[0..4], b"PK\x03\x04");
    let extracted = extract_directory_backup_zip(&backup_zip).unwrap();
    assert_eq!(extracted.len(), entries.len());
    let reimported = import_scanned_directory(&extracted).unwrap();
    assert_eq!(reimported.user_folder_id, "434139");
  }

  #[test]
  fn test_zip_export_sanitizes_filenames_and_sets_utf8_flag() {
    let catalog = crate::catalog::load_merged_catalog();
    let petg_cf = catalog
      .filaments
      .iter()
      .find(|f| f.code == "PETG-CF")
      .expect("PETG-CF should exist in catalog");
    let spool = FilamentSpool::from_catalog_entry(1, petg_cf, "hardened_steel");
    assert_eq!(spool.name, "OC - PETG-CF • 0.4 Hardened");
    assert_eq!(
      crate::models::sanitize_profile_filename("OC: PETG-CF • 0.4 Hardened"),
      "OC - PETG-CF • 0.4 Hardened.json"
    );
    assert_eq!(
      crate::models::sanitize_user_relative_path(
        "user/default/process/OC: 0.20mm Std • 200/300 • Arachne • By-Obj @Kobra S1.json"
      ),
      "user/default/process/OC - 0.20mm Std • 200-300 • Arachne • By-Obj @Kobra S1.json"
    );

    let rig = MachineRig::kobra_s1_hardened_steel_png();
    let procs = ProcessProfile::get_default_processes();
    let mut entries = Vec::new();
    let legacy_upd = PendingDiskUpdate {
      param_key: "process.notes".to_string(),
      param_label: "Process Profile Notes".to_string(),
      source_relative_path:
        "user/default/process/OC: 0.20mm Std • 200/300 • Arachne • By-Obj @KS1.json".to_string(),
      json_field_key: "notes".to_string(),
      old_disk_value: "(none)".to_string(),
      new_clean_value: procs[2].notes.clone(),
    };
    let _ = sync_live_state_to_entries(
      &mut entries,
      std::slice::from_ref(&rig),
      &rig.id,
      std::slice::from_ref(&spool),
      &procs,
      &procs[0].id,
      &["0".to_string()],
      1.0,
      "AnycubicSlicerNext.conf",
      &[legacy_upd],
      &serde_json::Map::new(),
    );

    assert!(entries
      .iter()
      .any(|e| e.relative_path == "user/default/filament/OC - PETG-CF • 0.4 Hardened.json"));
    // Verify all 5 process profiles exist right under `user/default/process/` with concise names
    // (0.20mm Standard, 0.20mm Quality, 0.20mm Speed, 0.12mm Quality, 0.28mm Speed) and no clutter
    let proc_entries: Vec<&ScannedFileEntry> = entries
      .iter()
      .filter(|e| e.relative_path.starts_with("user/default/process/"))
      .collect();
    assert_eq!(proc_entries.len(), 5);
    assert!(proc_entries
      .iter()
      .any(|e| e.filename == "OC - 0.20mm Standard @Kobra S1.json"));
    assert!(proc_entries
      .iter()
      .any(|e| e.filename == "OC - 0.20mm Quality @Kobra S1.json"));
    assert!(proc_entries
      .iter()
      .any(|e| e.filename == "OC - 0.20mm Speed @Kobra S1.json"));
    assert!(proc_entries
      .iter()
      .any(|e| e.filename == "OC - 0.12mm Quality @Kobra S1.json"));
    assert!(proc_entries
      .iter()
      .any(|e| e.filename == "OC - 0.28mm Speed @Kobra S1.json"));
    for pe in &proc_entries {
      assert_eq!(
        pe.relative_path.matches('/').count(),
        3,
        "Process path must be directly inside user/default/process/ with no subfolder: {}",
        pe.relative_path
      );
      assert!(
        !pe.filename.contains("Arachne")
          && !pe.filename.contains("By-Obj")
          && !pe.filename.contains("HQ")
          && !pe.filename.contains("Std")
          && !pe.filename.contains("High"),
        "Process filename should use Quality/Speed/Standard without High/Arachne/By-Obj/speed clutter: {}",
        pe.filename
      );
    }
    for entry in &entries {
      assert!(
        !entry.filename.contains(':'),
        "ZIP filename must not contain ':': {}",
        entry.filename
      );
      if entry.relative_path.starts_with("user/") && entry.relative_path.ends_with(".json") {
        let val: serde_json::Value =
          serde_json::from_slice(&entry.bytes).expect("Valid JSON preset in ZIP");
        let name_str = val["name"].as_str().expect("name must be string");
        assert!(
          !name_str.contains(':'),
          "Internal JSON 'name' in {} must NEVER contain ':' (Windows NTFS forbidden char): {}",
          entry.relative_path,
          name_str
        );
        if let Some(nd) = val.get("nozzle_diameter") {
          assert_eq!(nd, &serde_json::json!(["0.4"]));
        }
        if let Some(notes) = val.get("notes") {
          assert!(
            notes.is_string(),
            "Process/machine 'notes' in {} must be a scalar string, not an array: {:?}",
            entry.relative_path,
            notes
          );
        }
      }
    }

    let zip_bytes = build_directory_backup_zip(&entries);
    // Verify Bit 11 (0x0800 UTF-8 Language Encoding Flag) is set in the Local File Header
    let local_flags = u16::from_le_bytes([zip_bytes[6], zip_bytes[7]]);
    assert_eq!(local_flags & 0x0800, 0x0800);
  }

  #[test]
  fn test_anycubic_pla_cf_dropdown_and_conf_promotion_to_oc_anycubic_pla_cf() {
    let catalog = crate::catalog::load_merged_catalog();
    let ac_pla_cf = catalog
      .filaments
      .iter()
      .find(|f| f.brand == "Anycubic" && f.code == "PLA-CF")
      .expect("Anycubic PLA-CF must exist in catalog");
    let spool = FilamentSpool::from_catalog_entry(1, ac_pla_cf, "hardened_steel");
    assert_eq!(spool.name, "OC - Anycubic PLA-CF • 0.4 Hardened");
    assert_eq!(
      spool.inherits,
      "Anycubic PLA-CF @Anycubic Kobra S1 0.4 nozzle"
    );

    let rig = MachineRig::kobra_s1_hardened_steel_png();
    let exported = crate::threemf::export_standalone_filament_json(&spool, &rig);
    let val: serde_json::Value = serde_json::from_str(&exported).unwrap();
    assert_eq!(
      val.get("compatible_printers"),
      Some(&serde_json::json!(["Anycubic Kobra S1 0.4 nozzle"])),
      "OC - Anycubic PLA-CF must have compatible_printers = ['Anycubic Kobra S1 0.4 nozzle']: {}",
      exported
    );
    assert!(
      val.get("filament_vendor").is_none(),
      "OC - Anycubic PLA-CF must not emit filament_vendor: {}",
      exported
    );

    // Simulate a user directory where AnycubicSlicerNext.conf has "Anycubic PLA-CF @Anycubic Kobra S1 0.4 nozzle"
    // in filament_03 alongside OC - filaments and an OC - PLA-CF • 0.4 Hardened file on disk
    let mut entries = vec![
      ScannedFileEntry {
        relative_path: "AnycubicSlicerNext.conf".to_string(),
        filename: "AnycubicSlicerNext.conf".to_string(),
        bytes: r##"{
          "app": { "preset_folder": "434139", "version": "2.0.0.3", "flush_multiplier": "1.000000" },
          "models": [{ "model": "Anycubic Kobra S1", "nozzle_diameter": "0.4", "vendor": "Anycubic" }],
          "presets": { "machine": "Anycubic Kobra S1 0.4 nozzle - png" },
          "anycubic_presets": [
            {
              "machine": "Anycubic Kobra S1 0.4 nozzle",
              "process": "OC - 0.20mm Standard @Kobra S1",
              "filament": "OC - PETG-CF • 0.4 Hardened",
              "filament_01": "OC - PCTG • 0.4 Hardened",
              "filament_02": "OC - TPU for AMS • 0.4 Hardened",
              "filament_03": "Anycubic PLA-CF @Anycubic Kobra S1 0.4 nozzle",
              "filament_colors": "#BC4033,#658946,#E10600,#4B5563"
            },
            {
              "machine": "Anycubic Kobra S1 0.4 nozzle - png",
              "process": "OC - 0.20mm Standard @Kobra S1",
              "filament": "Anycubic PLA-CF @Anycubic Kobra S1 0.4 nozzle",
              "filament_01": "Anycubic PLA @Anycubic Kobra S1 0.4 nozzle",
              "filament_colors": "#BC4033,#658946"
            }
          ]
        }"##
          .as_bytes()
          .to_vec(),
      },
      ScannedFileEntry {
        relative_path: "user/434139/filament/OC - PETG-CF • 0.4 Hardened.json".to_string(),
        filename: "OC - PETG-CF • 0.4 Hardened.json".to_string(),
        bytes: r#"{
          "from": "User",
          "inherits": "Anycubic PETG-CF @Anycubic Kobra S1 0.4 nozzle",
          "name": "OC - PETG-CF • 0.4 Hardened",
          "filament_type": ["PETG-CF"],
          "nozzle_temperature": ["245"]
        }"#
          .as_bytes()
          .to_vec(),
      },
      ScannedFileEntry {
        relative_path: "user/434139/filament/OC - PCTG • 0.4 Hardened.json".to_string(),
        filename: "OC - PCTG • 0.4 Hardened.json".to_string(),
        bytes: r#"{
          "from": "User",
          "inherits": "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle",
          "name": "OC - PCTG • 0.4 Hardened",
          "filament_type": ["PCTG"],
          "nozzle_temperature": ["260"]
        }"#
          .as_bytes()
          .to_vec(),
      },
      ScannedFileEntry {
        relative_path: "user/434139/filament/OC - TPU for AMS • 0.4 Hardened.json".to_string(),
        filename: "OC - TPU for AMS • 0.4 Hardened.json".to_string(),
        bytes: r#"{
          "from": "User",
          "inherits": "Anycubic TPU @Anycubic Kobra S1 0.4 nozzle",
          "name": "OC - TPU for AMS • 0.4 Hardened",
          "filament_type": ["TPU for AMS"],
          "nozzle_temperature": ["230"]
        }"#
          .as_bytes()
          .to_vec(),
      },
      ScannedFileEntry {
        relative_path: "user/434139/filament/OC - PLA-CF • 0.4 Hardened.json".to_string(),
        filename: "OC - PLA-CF • 0.4 Hardened.json".to_string(),
        bytes: r#"{
          "compatible_printers": ["Anycubic i3 Mega S 0.4 nozzle"],
          "from": "User",
          "inherits": "Anycubic PLA-CF @Anycubic Kobra S1 0.4 nozzle",
          "name": "OC - PLA-CF • 0.4 Hardened",
          "filament_type": ["PLA-CF"],
          "nozzle_temperature": ["215"]
        }"#
          .as_bytes()
          .to_vec(),
      },
    ];

    let imported = import_scanned_directory(&entries).unwrap();
    assert_eq!(imported.filaments.len(), 4);
    assert_eq!(
      imported.filaments[3].name,
      "OC - Anycubic PLA-CF • 0.4 Hardened",
      "Slot #4 should be promoted to OC - Anycubic PLA-CF • 0.4 Hardened instead of loading raw default Anycubic PLA-CF"
    );
    assert!(
      !imported
        .filaments
        .iter()
        .any(|f| f.name == "Anycubic PLA-CF @Anycubic Kobra S1 0.4 nozzle"),
      "Raw default Anycubic PLA-CF @Anycubic Kobra S1 0.4 nozzle should not appear in imported filaments"
    );

    // Also verify sync_live_state_to_entries updates the existing AnycubicSlicerNext.conf with OC - Anycubic PLA-CF • 0.4 Hardened
    let procs = ProcessProfile::get_default_processes();
    let saved = sync_live_state_to_entries(
      &mut entries,
      &imported.machines,
      &imported.active_machine_id,
      &imported.filaments,
      &procs,
      &procs[0].id,
      &vec!["0".to_string(); 16],
      1.0,
      "AnycubicSlicerNext.conf",
      &[],
      &serde_json::Map::new(),
    );
    let conf_saved = saved
      .files
      .iter()
      .find(|f| f.relative_path == "AnycubicSlicerNext.conf")
      .expect("Existing AnycubicSlicerNext.conf must be updated and returned in save list");
    assert!(conf_saved
      .content
      .contains("OC - Anycubic PLA-CF • 0.4 Hardened"));
  }

  /// Regression test ensuring that the `.json` files written to disk via `sync_live_state_to_entries`
  /// and the `.3mf` `Metadata/project_settings.config` generated via `build_project_settings_config_json`
  /// are 100% identical across all machine, process, and 9-slot filament parameters — including when
  /// `sym_wet_filament` (40% RH and 65% RH), `env_tropical_climate`, hardened/diamondback nozzles,
  /// foaming TPU, and duplicate polymer slots are active.
  ///
  /// When this invariant holds, `PresetCollection::load_external_preset` in AnycubicSlicerNext / OrcaSlicer
  /// is guaranteed to take the `if (found && profile_print_params_same(it->config, cfg))` fast-path for all
  /// slots, never marking Slot 1 dirty (`is_dirty = true`) and never creating temporary `is_project_embedded`
  /// presets on Slots 2..N that get wiped back to `Anycubic PLA` on `New Project -> Discard`.
  #[test]
  fn test_3mf_and_disk_entries_exact_parity_across_all_transforms_and_wet_filament() {
    use crate::lua_engine::embed_param_defaults_in_lua;
    use crate::orca_profile::OrcaProfile;
    use crate::transformations::TransformationEngine;
    use std::collections::HashMap;

    for rh in [20, 40, 65] {
      for nozzle_type in ["orca_hardened_steel", "diamondback", "orca_brass"] {
        let mut entries = build_reference_anycubic_entries();
        let imported = import_scanned_directory(&entries).unwrap();
        let mut rig = imported.machines[0].clone();
        let noz_cfg = crate::constants::constants().lookup_nozzle(nozzle_type);
        rig.nozzle_type = nozzle_type.to_string();
        rig.nozzle_material = noz_cfg.material_label.clone();
        rig.nozzle_name = noz_cfg.default_name.clone();
        let (_, hrc) = rig.orca_machine_nozzle_type_and_hrc();
        rig.nozzle_hrc = hrc;
        rig.climate_preset = "tropical".to_string();
        rig.ambient_temp_c = 30;
        rig.humidity_pct = 75;
        rig.refresh_title_and_notes(true);

        let mut filaments = imported.filaments.clone();
        // Add a foaming TPU spool and a duplicate polymer slot with different color/id
        let catalog = crate::catalog::load_merged_catalog();
        if let Some(tpu_entry) = catalog.filaments.iter().find(|f| f.code == "TPU") {
          let mut foaming =
            FilamentSpool::from_catalog_entry(filaments.len() + 1, tpu_entry, &rig.nozzle_type);
          foaming.apply_finish_change("Foaming", &rig.nozzle_type);
          filaments.push(foaming);
        }
        let mut dup_spool = filaments.last().unwrap().clone();
        dup_spool.id = "spool_dup_oc".to_string();
        dup_spool.color_hex = "#FF00FF".to_string();
        filaments.push(dup_spool);

        for sp in &mut filaments {
          sp.recompute_for_nozzle(&rig.nozzle_type);
          sp.refresh_thermal_deltas(&rig.nozzle_type);
        }

        let procs = ProcessProfile::get_default_processes();
        let active_proc = &procs[1]; // 0.20mm Standard

        let mut rules = TransformationEngine::get_default_rules();
        TransformationEngine::sync_rules_for_rig(
          &mut rules,
          &rig.nozzle_type,
          &rig.nozzle_material,
          rig.ace_pro_units,
        );
        TransformationEngine::sync_weather_rule_for_rig(&mut rules, &rig);
        for rule in &mut rules {
          if rule.id == "sym_wet_filament" {
            rule.enabled = rh > 20;
            let mut params = HashMap::new();
            params.insert("filament_humidity_pct".to_string(), rh.to_string());
            rule.lua_code = embed_param_defaults_in_lua(&rule.lua_code, &params);
          } else if matches!(
            rule.id.as_str(),
            "symptom_bed_adhesion_petg" | "filament_pctg_antistringing"
          ) {
            rule.enabled = true;
          }
        }

        let base_profile = OrcaProfile::get_stock_kobra_s1();
        let slots_json: Vec<serde_json::Value> = filaments
          .iter()
          .map(|s| {
            serde_json::json!({
              "name": s.name,
              "material_type": s.material_type,
              "color_hex": s.color_hex,
              "opacity": s.opacity,
              "pigment_stickiness": s.pigment_stickiness,
            })
          })
          .collect();
        let eval_ctx = serde_json::json!({
          "printer_model": rig.printer_model,
          "hotend": rig.hotend,
          "nozzle_type": rig.nozzle_type,
          "nozzle_material": rig.nozzle_material,
          "nozzle_diameter": rig.nozzle_diameter,
          "hotend_max_flow": rig.max_volumetric_flow_limit,
          "hotend_max_temp_c": crate::catalog::machine_constants(&rig.printer_model).max_hotend_temp_c,
          "printer_kinematics_class": rig.kinematics_class(),
          "travel_accel_target_mm2": rig.travel_accel_policy().travel_accel_target_mm2,
          "travel_accel_floor_mm2": rig.travel_accel_policy().travel_accel_floor_mm2,
          "melt_zone_multiplier": rig.melt_zone_multiplier,
          "flush_multiplier": 1.0,
          "layer_height": active_proc.layer_height,
          "line_width": active_proc.line_width,
          "filament_type": filaments[0].material_type,
          "addons": rig.addons,
          "climate_preset": rig.climate_preset,
          "ambient_temp_c": rig.ambient_temp_c,
          "humidity_pct": rig.humidity_pct,
          "slots": slots_json,
        });
        let eval_res = TransformationEngine::evaluate_stack(&base_profile, &rules, &eval_ctx);
        let derived_overrides = &eval_res.resulting_profile.values;

        let machines = vec![rig.clone()];
        let _saved = sync_live_state_to_entries(
          &mut entries,
          &machines,
          &rig.id,
          &filaments,
          &procs,
          &active_proc.id,
          &eval_res.flush_matrix,
          1.0,
          "AnycubicSlicerNext.conf",
          &[],
          derived_overrides,
        );

        let mach_fname = crate::models::sanitize_profile_filename(&rig.name);
        let proc_fname = crate::models::sanitize_profile_filename(&active_proc.name);

        let machine_disk_json = entries
          .iter()
          .find(|e| e.relative_path.contains("/machine/") && e.filename == mach_fname)
          .map(|e| String::from_utf8_lossy(&e.bytes).to_string())
          .expect("Machine JSON must exist in entries after sync_live_state_to_entries");

        let process_disk_json = entries
          .iter()
          .find(|e| e.relative_path.contains("/process/") && e.filename == proc_fname)
          .map(|e| String::from_utf8_lossy(&e.bytes).to_string())
          .expect("Process JSON must exist in entries after sync_live_state_to_entries");

        let mut filament_disk_jsons: HashMap<String, String> = HashMap::new();
        for sp in &filaments {
          let f_id = sp.format_concise_title();
          let f_fname = crate::models::sanitize_profile_filename(&f_id);
          let f_json = entries
            .iter()
            .find(|e| e.relative_path.contains("/filament/") && e.filename == f_fname)
            .map(|e| String::from_utf8_lossy(&e.bytes).to_string())
            .unwrap_or_else(|| panic!("Filament JSON '{}' must exist in entries", f_fname));
          filament_disk_jsons.insert(f_id, f_json);
        }

        let project_settings_json = crate::threemf::build_project_settings_config_json(
          &rig,
          active_proc,
          &filaments,
          &eval_res.flush_matrix,
          derived_overrides,
        );

        if let Err(diffs) = crate::threemf::verify_project_settings_matches_standalone_presets(
          &project_settings_json,
          &machine_disk_json,
          &process_disk_json,
          &filament_disk_jsons,
        ) {
          panic!(
            "3MF vs Disk JSON parity failed for RH={}% nozzle={}:\n  {}",
            rh,
            nozzle_type,
            diffs.join("\n  ")
          );
        }
      }
    }
  }

  /// Regression test for a nozzle switch (Hardened Steel -> MicroSwiss Diamondback):
  /// every `OC -` preset is renamed (`• 0.4 Hardened` -> `• 0.4 Diamondback`), and the save sync must
  /// 1. prune the stale Hardened machine/process/filament `.json` entries and return them as
  ///    `deletions` for `/api/local-slicer-save` (never touching non-OC user presets),
  /// 2. rewrite `AnycubicSlicerNext.conf` so `presets.machine` points at the renamed rig and no
  ///    `anycubic_presets` row still references the deleted Hardened machine, and
  /// 3. rename filament presets with the exact same nozzle tag as the machine title ("Diamondback").
  #[test]
  fn test_nozzle_switch_to_diamondback_prunes_stale_hardened_presets_on_save() {
    // Directory state from a previous Hardened Steel save: OC machine + OC filaments + conf bound to them.
    let mut entries = build_reference_anycubic_entries();
    entries.retain(|e| e.filename != "AnycubicSlicerNext.conf");
    entries.push(ScannedFileEntry {
      relative_path: "AnycubicSlicerNext.conf".to_string(),
      filename: "AnycubicSlicerNext.conf".to_string(),
      bytes: r##"{
        "app": { "preset_folder": "434139", "version": "2.0.0.3", "flush_multiplier": "1.000000" },
        "models": [{ "model": "Anycubic Kobra S1", "nozzle_diameter": "0.4", "vendor": "Anycubic" }],
        "presets": { "machine": "OC - Kobra S1 • 0.4 Hardened" },
        "anycubic_presets": [{
          "machine": "OC - Kobra S1 • 0.4 Hardened",
          "process": "OC - 0.20mm Standard @Kobra S1",
          "filament": "OC - PETG • 0.4 Hardened",
          "filament_01": "OC - PCTG • 0.4 Hardened",
          "filament_colors": "#BC4033,#658946"
        }]
      }"##
        .as_bytes()
        .to_vec(),
    });
    entries.push(ScannedFileEntry {
      relative_path: "user/434139/machine/OC - Kobra S1 • 0.4 Hardened.json".to_string(),
      filename: "OC - Kobra S1 • 0.4 Hardened.json".to_string(),
      bytes: r#"{
        "from": "User",
        "inherits": "Anycubic Kobra S1 0.4 nozzle",
        "name": "OC - Kobra S1 • 0.4 Hardened",
        "nozzle_type": "hardened_steel",
        "nozzle_hrc": "55"
      }"#
        .as_bytes()
        .to_vec(),
    });
    for (fname, inherits, fil_type, temp) in [
      (
        "OC - PETG • 0.4 Hardened",
        "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle",
        "PETG",
        "235",
      ),
      (
        "OC - PCTG • 0.4 Hardened",
        "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle",
        "PCTG",
        "260",
      ),
    ] {
      entries.push(ScannedFileEntry {
        relative_path: format!("user/434139/filament/{}.json", fname),
        filename: format!("{}.json", fname),
        bytes: format!(
          r#"{{"from": "User", "inherits": "{}", "name": "{}", "filament_type": ["{}"], "nozzle_temperature": ["{}"]}}"#,
          inherits, fname, fil_type, temp
        )
        .into_bytes(),
      });
    }

    let mut imported = import_scanned_directory(&entries).unwrap();

    // Simulate the Machine tab nozzle change to MicroSwiss Diamondback (mirrors on_change_nozzle).
    let expected_tag;
    {
      let rig = imported
        .machines
        .iter_mut()
        .find(|m| m.id == imported.active_machine_id)
        .expect("active rig");
      assert_eq!(rig.name, "OC - Kobra S1 • 0.4 Hardened");
      rig.nozzle_type = "diamondback".to_string();
      rig.nozzle_material = "MicroSwiss Diamondback (PCD)".to_string();
      rig.nozzle_name = "MicroSwiss Diamondback PCD 0.40mm".to_string();
      // MicroSwiss nozzles only fit the MicroSwiss FlowTech hotend — on_change_nozzle installs it.
      if !rig.addons.iter().any(|a| a == "flowtech_hotend") {
        rig.addons.push("flowtech_hotend".to_string());
      }
      rig.hotend = "MicroSwiss FlowTech All-Metal Hotend".to_string();
      let (_, hrc) = rig.orca_machine_nozzle_type_and_hrc();
      rig.nozzle_hrc = hrc;
      rig.refresh_title_and_notes(rig.name.starts_with("OC -"));
      assert_eq!(rig.name, "OC - Kobra S1 • 0.4 Diamondback +FlowTech");
      expected_tag = rig.short_nozzle_tag().to_string();
    }
    for spool in imported.filaments.iter_mut() {
      spool.recompute_for_nozzle("diamondback");
    }

    let procs = ProcessProfile::get_default_processes();
    let plan = sync_live_state_to_entries(
      &mut entries,
      &imported.machines,
      &imported.active_machine_id,
      &imported.filaments,
      &procs,
      &procs[0].id,
      &vec!["0".to_string(); 16],
      1.0,
      "AnycubicSlicerNext.conf",
      &[],
      &serde_json::Map::new(),
    );

    // 1. Stale Hardened presets are pruned from entries and returned as deletions.
    for stale in [
      "user/434139/machine/OC - Kobra S1 • 0.4 Hardened.json",
      "user/434139/filament/OC - PETG • 0.4 Hardened.json",
      "user/434139/filament/OC - PCTG • 0.4 Hardened.json",
    ] {
      assert!(
        plan.deletions.iter().any(|d| d == stale),
        "deletions must contain {} (got {:?})",
        stale,
        plan.deletions
      );
      assert!(
        !entries.iter().any(|e| e.relative_path == stale),
        "{} must be pruned from entries",
        stale
      );
    }
    // Only WebConfig-managed OC presets are ever deleted; user/slicer presets stay untouched.
    assert!(plan
      .deletions
      .iter()
      .all(|d| d.rsplit('/').next().unwrap_or("").starts_with("OC -")));
    assert!(entries
      .iter()
      .any(|e| e.filename == "Anycubic Kobra S1 0.4 nozzle - png.json"));

    // 2. Renamed presets are written with the same nozzle tag as the machine title.
    assert!(entries
      .iter()
      .any(|e| e.filename == "OC - Kobra S1 • 0.4 Diamondback +FlowTech.json"));
    for spool in &imported.filaments {
      // Only WebConfig-managed `OC -` presets carry the nozzle tag; the user's own disk
      // presets (e.g. "Anycubic PETG - hotbed") keep their original names.
      if !(spool.name.starts_with("OC -") || spool.name.starts_with("OC:")) {
        continue;
      }
      assert!(
        spool.name.ends_with(&format!("• 0.4 {}", expected_tag)),
        "spool '{}' must carry the machine's nozzle tag",
        spool.name
      );
      assert!(
        entries
          .iter()
          .any(|e| e.filename == crate::models::sanitize_profile_filename(&spool.name)),
        "renamed spool file must exist in entries: {}",
        spool.name
      );
    }

    // 3. The conf points at the renamed rig and drops the stale Hardened machine row.
    let conf_entry = entries
      .iter()
      .find(|e| e.filename == "AnycubicSlicerNext.conf")
      .expect("conf entry");
    let conf_text = String::from_utf8_lossy(&conf_entry.bytes);
    let conf_json: serde_json::Value =
      serde_json::from_str(conf_text.split("# MD5").next().unwrap().trim()).unwrap();
    assert_eq!(
      conf_json["presets"]["machine"].as_str().unwrap(),
      "OC - Kobra S1 • 0.4 Diamondback +FlowTech"
    );
    let rows = conf_json["anycubic_presets"].as_array().unwrap();
    assert!(
      !rows
        .iter()
        .any(|r| r["machine"].as_str() == Some("OC - Kobra S1 • 0.4 Hardened")),
      "stale Hardened machine row must be dropped from anycubic_presets"
    );
    assert!(rows.iter().any(|r| r["machine"].as_str()
      == Some("OC - Kobra S1 • 0.4 Diamondback +FlowTech")
      && r["filament"].as_str() == Some("OC - PETG • 0.4 Diamondback")));
  }

  /// The filament-preset nozzle tag must stay in lockstep with `MachineRig::short_nozzle_tag`
  /// for every nozzle type (e.g. `OC - PETG • 0.4 Diamondback` matches `OC - Kobra S1 • 0.4 Diamondback`).
  #[test]
  fn test_filament_nozzle_tag_matches_machine_title_tag_for_all_nozzle_types() {
    for nozzle_type in [
      "brass",
      "orca_brass",
      "microswiss_brass",
      "hardened_steel",
      "ruby_brass",
      "cm2",
      "cht_cm2",
      "cht",
      "diamondback",
    ] {
      let mut rig = MachineRig::kobra_s1_hardened_steel_png();
      rig.nozzle_type = nozzle_type.to_string();
      rig.nozzle_material = "Generic".to_string(); // force the type-only ladder to resolve the tag
      let expected_tag = rig.short_nozzle_tag();

      let mut spool = FilamentSpool::from_catalog_entry(
        1,
        &crate::catalog::load_merged_catalog()
          .filaments
          .iter()
          .find(|f| f.code == "PETG")
          .unwrap()
          .clone(),
        nozzle_type,
      );
      assert!(
        spool.name.ends_with(&format!("• 0.4 {}", expected_tag)),
        "catalog spool '{}' must end with machine tag '{}' for nozzle_type={}",
        spool.name,
        expected_tag,
        nozzle_type
      );

      spool.name = "OC - PETG • 0.4 Hardened".to_string();
      spool.recompute_for_nozzle(nozzle_type);
      assert!(
        spool.name.ends_with(&format!("• 0.4 {}", expected_tag)),
        "renamed spool '{}' must end with machine tag '{}' for nozzle_type={}",
        spool.name,
        expected_tag,
        nozzle_type
      );
    }
  }

  /// Regression test for the user-visible bug where a Diamondback nozzle switch left BOTH preset
  /// generations on disk (`OC - … • 0.4 Hardened` from 17:38:30 and `OC - … • 0.4 Diamondback`
  /// from 17:38:35) with `AnycubicSlicerNext.conf` still bound to the stale Hardened machine:
  /// re-import must keep only the newest OC incarnation as a rig (and activate it), skip OC
  /// filament presets tagged with the retired nozzle, and the next save must delete every stale
  /// Hardened preset file plus drop the stale conf row.
  #[test]
  fn test_import_prefers_newest_oc_incarnation_and_prunes_older_tag_presets() {
    let mut entries = build_reference_anycubic_entries();
    entries.retain(|e| e.filename != "AnycubicSlicerNext.conf");
    entries.push(ScannedFileEntry {
      relative_path: "AnycubicSlicerNext.conf".to_string(),
      filename: "AnycubicSlicerNext.conf".to_string(),
      bytes: r##"{
        "app": { "preset_folder": "434139", "version": "2.0.0.3", "flush_multiplier": "1.000000" },
        "models": [{ "model": "Anycubic Kobra S1", "nozzle_diameter": "0.4", "vendor": "Anycubic" }],
        "presets": { "machine": "OC - Kobra S1 • 0.4 Hardened" },
        "anycubic_presets": [{
          "machine": "OC - Kobra S1 • 0.4 Hardened",
          "process": "OC - 0.20mm Standard @Kobra S1",
          "filament": "OC - PETG • 0.4 Hardened",
          "filament_colors": "#BC4033"
        }]
      }"##
        .as_bytes()
        .to_vec(),
    });
    // Both OC machine incarnations exist on disk; the Diamondback one was saved 5 seconds later.
    entries.push(ScannedFileEntry {
      relative_path: "user/434139/machine/OC - Kobra S1 • 0.4 Hardened.json".to_string(),
      filename: "OC - Kobra S1 • 0.4 Hardened.json".to_string(),
      bytes: r#"{
        "from": "User",
        "inherits": "Anycubic Kobra S1 0.4 nozzle",
        "name": "OC - Kobra S1 • 0.4 Hardened",
        "nozzle_type": "hardened_steel",
        "printer_timestamp": "2026-11-02 17:38:30"
      }"#
        .as_bytes()
        .to_vec(),
    });
    entries.push(ScannedFileEntry {
      relative_path: "user/434139/machine/OC - Kobra S1 • 0.4 Diamondback.json".to_string(),
      filename: "OC - Kobra S1 • 0.4 Diamondback.json".to_string(),
      bytes: r#"{
        "from": "User",
        "inherits": "Anycubic Kobra S1 0.4 nozzle",
        "name": "OC - Kobra S1 • 0.4 Diamondback",
        "nozzle_type": "brass",
        "printer_timestamp": "2026-11-02 17:38:35"
      }"#
        .as_bytes()
        .to_vec(),
    });
    for (fname, fil_type, temp) in [
      ("OC - PETG • 0.4 Hardened", "PETG", "235"),
      ("OC - PETG • 0.4 Diamondback", "PETG", "225"),
    ] {
      entries.push(ScannedFileEntry {
        relative_path: format!("user/434139/filament/{}.json", fname),
        filename: format!("{}.json", fname),
        bytes: format!(
          r#"{{"from": "User", "inherits": "Anycubic PETG @Anycubic Kobra S1 0.4 nozzle", "name": "{}", "filament_type": ["{}"], "nozzle_temperature": ["{}"]}}"#,
          fname, fil_type, temp
        )
        .into_bytes(),
      });
    }

    let imported = import_scanned_directory(&entries).unwrap();

    // Only the newest OC machine incarnation imports, and it becomes the active rig. The rig
    // keeps its disk preset name, but import heals the MicroSwiss nozzle -> FlowTech hotend
    // coupling (add-on installed + hotend field updated) even though the file never listed it.
    assert!(imported
      .machines
      .iter()
      .any(|m| m.name == "OC - Kobra S1 • 0.4 Diamondback"));
    assert!(
      !imported
        .machines
        .iter()
        .any(|m| m.name == "OC - Kobra S1 • 0.4 Hardened"),
      "stale Hardened machine incarnation must not import as a rig"
    );
    let active_rig = imported
      .machines
      .iter()
      .find(|m| m.id == imported.active_machine_id)
      .unwrap();
    assert_eq!(active_rig.name, "OC - Kobra S1 • 0.4 Diamondback");
    assert_eq!(active_rig.short_nozzle_tag(), "Diamondback");
    assert!(active_rig.addons.iter().any(|a| a == "flowtech_hotend"));
    assert_eq!(active_rig.hotend, "MicroSwiss FlowTech All-Metal Hotend");

    // The Hardened-tagged OC filament preset is a stale incarnation and does not import.
    assert!(imported
      .filaments
      .iter()
      .any(|f| f.name == "OC - PETG • 0.4 Diamondback"));
    assert!(!imported
      .filaments
      .iter()
      .any(|f| f.name == "OC - PETG • 0.4 Hardened"));

    // The next save prunes every stale Hardened preset file and rebinds the conf to the current rig.
    let procs = ProcessProfile::get_default_processes();
    let plan = sync_live_state_to_entries(
      &mut entries,
      &imported.machines,
      &imported.active_machine_id,
      &imported.filaments,
      &procs,
      &procs[0].id,
      &vec!["0".to_string(); 16],
      1.0,
      "AnycubicSlicerNext.conf",
      &[],
      &serde_json::Map::new(),
    );
    assert!(plan
      .deletions
      .contains(&"user/434139/machine/OC - Kobra S1 • 0.4 Hardened.json".to_string()));
    assert!(plan
      .deletions
      .contains(&"user/434139/filament/OC - PETG • 0.4 Hardened.json".to_string()));
    // Current Diamondback presets are never deleted (the machine keeps its disk name), and the
    // healed FlowTech hotend is written back into its notes.
    assert!(
      !plan.deletions.iter().any(|d| d.contains("Diamondback")),
      "current Diamondback presets must never be deleted: {:?}",
      plan.deletions
    );
    let healed_machine = entries
      .iter()
      .find(|e| e.filename == "OC - Kobra S1 • 0.4 Diamondback.json")
      .expect("Diamondback machine file must be rewritten in place");
    assert!(String::from_utf8_lossy(&healed_machine.bytes).contains("MicroSwiss FlowTech"));
    for stale in [
      "user/434139/machine/OC - Kobra S1 • 0.4 Hardened.json",
      "user/434139/filament/OC - PETG • 0.4 Hardened.json",
    ] {
      assert!(!entries.iter().any(|e| e.relative_path == stale));
    }
    let conf_entry = entries
      .iter()
      .find(|e| e.filename == "AnycubicSlicerNext.conf")
      .unwrap();
    let conf_text = String::from_utf8_lossy(&conf_entry.bytes);
    let conf_json: serde_json::Value =
      serde_json::from_str(conf_text.split("# MD5").next().unwrap().trim()).unwrap();
    assert_eq!(
      conf_json["presets"]["machine"].as_str().unwrap(),
      "OC - Kobra S1 • 0.4 Diamondback"
    );
    assert!(!conf_json["anycubic_presets"]
      .as_array()
      .unwrap()
      .iter()
      .any(|r| r["machine"].as_str() == Some("OC - Kobra S1 • 0.4 Hardened")));
  }

  #[test]
  fn test_tpu_air_material_change_and_10slot_export_roundtrip() {
    let mut rig = MachineRig::kobra_s1_hardened_steel_png();
    rig.nozzle_type = "diamondback".to_string();
    rig.nozzle_material = "Diamondback PCD".to_string();
    rig.nozzle_name = "Diamondback PCD 0.40mm".to_string();
    rig.nozzle_hrc = 68;
    rig.ace_pro_units = 2;
    rig.addons = vec![
      "flowtech_hotend".to_string(),
      "microswiss_duct".to_string(),
      "hollow_front_back_covers".to_string(),
    ];
    rig.refresh_title_and_notes(true);

    let cat = crate::catalog::load_merged_catalog();
    let make_spool = |idx: usize, brand: &str, code: &str| -> FilamentSpool {
      let entry = cat
        .filaments
        .iter()
        .find(|f| f.brand.eq_ignore_ascii_case(brand) && f.code.eq_ignore_ascii_case(code))
        .unwrap_or_else(|| panic!("missing catalog filament {}::{}", brand, code));
      let mut sp = FilamentSpool::from_catalog_entry(idx, entry, &rig.nozzle_type);
      sp.recompute_for_rig(&rig);
      sp
    };

    // Regression #1: Switching a Generic PC-CF spool to Siraya Tech `TPU Air 85A` via
    // `apply_material_change` must NOT collapse into Generic TPU (Basic).
    let mut tpu_air = make_spool(9, "Generic", "PC-CF");
    tpu_air.apply_material_change("TPU Air 85A", &rig.nozzle_type);
    assert_eq!(tpu_air.brand, "Siraya Tech");
    assert_eq!(tpu_air.material_type, "TPU Air 85A");
    assert_eq!(tpu_air.finish_type, "Foaming");
    assert!(tpu_air.is_siraya_foaming_air());
    assert!(
      tpu_air.name.contains("Siraya Tech TPU Air 85A → 75A"),
      "unexpected TPU Air title: {}",
      tpu_air.name
    );
    assert!(
      crate::models::sanitize_profile_filename(&tpu_air.name)
        .contains("Siraya Tech TPU Air 85A → 75A"),
      "sanitize_profile_filename must preserve → arrow: {}",
      crate::models::sanitize_profile_filename(&tpu_air.name)
    );
    assert!((tpu_air.flow_ratio - 0.67).abs() < 0.02);

    // Also verify TPU Air 95A (250°C -> 85A) keeps its 95A foaming curve instead of snapping to 235°C/0.96
    let mut tpu_air_95 = make_spool(11, "Generic", "PLA");
    tpu_air_95.apply_material_change("TPU Air 95A (250°C -> 85A)", &rig.nozzle_type);
    assert_eq!(tpu_air_95.brand, "Siraya Tech");
    assert_eq!(tpu_air_95.finish_type, "Foaming");
    assert_eq!(tpu_air_95.brass_base_temp, 250);
    assert!((tpu_air_95.flow_ratio - 0.64).abs() < 0.02);

    // Regression #1b: Changing Shore slider on a `(250°C -> 75A)` catalog entry must NOT snap back
    // to 75A, and stripping embedded `.3mf)` suffixes with nested `(9)` must recover the exact title.
    let mut tpu_air_slider = make_spool(12, "Generic", "TPU");
    tpu_air_slider.apply_material_change("TPU Air 85A (250°C -> 75A)", &rig.nozzle_type);
    assert_eq!(tpu_air_slider.effective_foaming_shore_a(), 75);
    tpu_air_slider.apply_foaming_shore_hardness(65, &rig.nozzle_type);
    assert_eq!(tpu_air_slider.effective_foaming_shore_a(), 65);
    assert!(
      tpu_air_slider.name.contains("Siraya Tech TPU Air 85A → 65A"),
      "Shore slider update lost → 65A tag: {}",
      tpu_air_slider.name
    );
    tpu_air_slider.apply_brand_change("Generic", &rig.nozzle_type);
    assert_eq!(tpu_air_slider.finish_type, "Foaming");
    assert!(
      tpu_air_slider.name.contains("65A"),
      "Brand change on foaming TPU must preserve Shore A: {}",
      tpu_air_slider.name
    );
    assert_eq!(
      crate::models::strip_embedded_3mf_suffix(
        "OC - TPU • 0.4 Diamondback(Kobra_ACEPro_10Slot_Loadout (9).3mf)"
      ),
      "OC - TPU • 0.4 Diamondback"
    );

    // Regression #2: Full 10-slot loadout (8 ACE Pro slots with TPU for ACE at Slot #3 +
    // Reserve Slot #9 Siraya Tech TPU Air + Reserve Slot #10 Anycubic TPU 95A).
    let spools = vec![
      make_spool(1, "Generic", "PCTG"),
      make_spool(2, "Generic", "PETG"),
      make_spool(3, "Anycubic", "TPU for ACE"),
      make_spool(4, "Anycubic", "PLA-CF"),
      make_spool(5, "Generic", "PCTG"),
      make_spool(6, "Generic", "PETG-CF"),
      make_spool(7, "Generic", "PCTG"),
      make_spool(8, "Anycubic", "ABS"),
      tpu_air.clone(),
      make_spool(10, "Anycubic", "TPU 95A"),
    ];
    let procs = ProcessProfile::get_default_processes();
    let flush_matrix = vec!["150".to_string(); spools.len() * spools.len()];
    let mut precomputed = HashMap::new();
    for sp in &spools {
      let title = sp.format_concise_title_for_rig(&rig);
      let j = crate::threemf::export_standalone_filament_json_with_overrides(
        sp,
        &rig,
        &serde_json::Map::new(),
      );
      precomputed.insert(title, j);
    }

    let mut entries = Vec::new();
    let plan = sync_live_state_to_entries_with_precomputed_filaments(
      &mut entries,
      std::slice::from_ref(&rig),
      &rig.id,
      &spools,
      &procs,
      &procs[0].id,
      &flush_matrix,
      1.0,
      "AnycubicSlicerNext.conf",
      &[],
      &serde_json::Map::new(),
      &HashMap::new(),
      Some(&precomputed),
    );

    let air_title = tpu_air.format_concise_title_for_rig(&rig);
    let air_fname = crate::models::sanitize_profile_filename(&air_title);
    let air_entry = entries
      .iter()
      .find(|e| e.filename == air_fname)
      .unwrap_or_else(|| panic!("Missing TPU Air file '{}' in exported entries!", air_fname));
    let air_val: serde_json::Value = serde_json::from_slice(&air_entry.bytes).unwrap();
    assert_eq!(air_val["name"].as_str(), Some(air_title.as_str()));
    assert_eq!(air_val["filament_type"][0].as_str(), Some("TPU"));
    assert_eq!(air_val["filament_flow_ratio"][0].as_str(), Some("0.67"));
    assert_eq!(air_val["filament_retraction_length"][0].as_str(), Some("0"));
    assert_eq!(air_val["filament_z_hop"][0].as_str(), Some("0"));
    assert_eq!(air_val["additional_cooling_fan_speed"][0].as_str(), Some("0"));
    assert!(
      !plan.deletions.iter().any(|d| d.contains(&air_fname)),
      "TPU Air must never be marked for deletion: {:?}",
      plan.deletions
    );

    // Verify AnycubicSlicerNext.conf keeps ALL 10 slots in exact order (TPU for ACE stays Slot #3,
    // TPU Air stays Slot #9, TPU 95A stays Slot #10).
    let conf_entry = entries
      .iter()
      .find(|e| e.filename == "AnycubicSlicerNext.conf")
      .unwrap();
    let conf_json: serde_json::Value =
      serde_json::from_str(&String::from_utf8_lossy(&conf_entry.bytes)).unwrap();
    let p0 = &conf_json["anycubic_presets"][0];
    assert_eq!(
      p0["filament_02"].as_str(),
      Some("OC - Anycubic TPU for ACE • 0.4 Diamondback")
    );
    assert_eq!(p0["filament_08"].as_str(), Some(air_title.as_str()));
    assert_eq!(
      p0["filament_09"].as_str(),
      Some("OC - Anycubic TPU 95A • 0.4 Diamondback")
    );

    // Regression #3: Mirroring into `user/434139/` + `user/default/` and re-importing must
    // deduplicate presets, keep unique spool IDs, and preserve TPU Air 75A on Diamondback.
    let mut mirrored = entries.clone();
    for e in &entries {
      if let Some(rest) = e.relative_path.strip_prefix("user/default/") {
        mirrored.push(ScannedFileEntry {
          relative_path: format!("user/434139/{}", rest),
          filename: e.filename.clone(),
          bytes: e.bytes.clone(),
        });
      }
    }
    let reimported = import_scanned_directory(&mirrored).unwrap();
    assert_eq!(
      reimported.filaments.len(),
      10,
      "Mirrored user/434139 + user/default folders must not duplicate filaments"
    );
    let unique_ids: std::collections::HashSet<&str> =
      reimported.filaments.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(unique_ids.len(), reimported.filaments.len());
    let reimported_air = &reimported.filaments[8];
    assert_eq!(reimported_air.brand, "Siraya Tech");
    assert_eq!(reimported_air.finish_type, "Foaming");
    assert_eq!(reimported_air.effective_foaming_shore_a(), 75);
    assert_eq!(reimported_air.name, air_title);

    // Regression #4: Syncing on a 0.6mm rig must NOT schedule the newly written 0.6mm TPU Air
    // file for deletion.
    let mut rig06 = rig.clone();
    rig06.nozzle_diameter = "0.6".to_string();
    rig06.refresh_title_and_notes(true);
    let mut entries06 = Vec::new();
    let _first = sync_live_state_to_entries(
      &mut entries06,
      std::slice::from_ref(&rig06),
      &rig06.id,
      &spools,
      &procs,
      &procs[0].id,
      &flush_matrix,
      1.0,
      "AnycubicSlicerNext.conf",
      &[],
      &serde_json::Map::new(),
    );
    let second = sync_live_state_to_entries(
      &mut entries06,
      std::slice::from_ref(&rig06),
      &rig06.id,
      &spools,
      &procs,
      &procs[0].id,
      &flush_matrix,
      1.0,
      "AnycubicSlicerNext.conf",
      &[],
      &serde_json::Map::new(),
    );
    let air06_fname =
      crate::models::sanitize_profile_filename(&tpu_air.format_concise_title_for_rig(&rig06));
    assert!(
      entries06.iter().any(|e| e.filename == air06_fname),
      "0.6mm TPU Air file '{}' must exist after second sync",
      air06_fname
    );
    assert!(
      !second.deletions.iter().any(|d| d.contains(&air06_fname)),
      "0.6mm TPU Air file '{}' must never be in deletions: {:?}",
      air06_fname,
      second.deletions
    );
  }
}
