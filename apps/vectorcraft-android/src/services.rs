//! The app's platform services on Android: the file system, as the desktop app has it
//! (`apps/vectorcraft/src/host_services.rs`). What is written goes on to the user's folders through [`TabletFiles`].

use std::io::{Read as _, Write};
use std::path::Path;
use std::sync::Arc;

use vectorcraft_engine::cmd::fileio;
use vectorcraft_ui_egui::Services;

use crate::bridge::TabletFiles;

/// A device or pipe may never end: only a regular file is read.
fn regular(path: &str) -> Result<(), String> {
    if std::fs::metadata(path).map_err(|error| error.to_string())?.is_file() { Ok(()) } else { Err(format!("{path}: not a file")) }
}

fn read(path: &str) -> Result<Vec<u8>, String> {
    regular(path)?;
    std::fs::read(path).map_err(|error| error.to_string())
}

fn read_head(path: &str, max: usize) -> Result<Vec<u8>, String> {
    regular(path)?;
    let mut head = Vec::new();
    std::fs::File::open(path).and_then(|file| file.take(max as u64).read_to_end(&mut head)).map_err(|error| error.to_string())?;
    Ok(head)
}

/// A failed write keeps the old file.
fn write(files: &TabletFiles, path: &str, bytes: &[u8]) -> Result<(), String> {
    fileio::write_atomic(Path::new(path), bytes).map_err(|error| error.to_string())?;
    files.publish(Path::new(path));
    Ok(())
}

/// Creates a whole new file; `Ok(false)` when its name is taken.
fn write_new(files: &TabletFiles, path: &str, bytes: &[u8]) -> Result<bool, String> {
    match fileio::write_new_file_with(path, |file| file.write_all(bytes)) {
        Ok(()) => {
            files.publish(Path::new(path));
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

/// The services. File dialogs, links, the pen and the clipboard are the host's and the framework's; Print saves a PDF.
pub(crate) fn services(files: &Arc<TabletFiles>) -> Services {
    let [plain, shared, new, save, stream, native] = std::array::from_fn(|_| Arc::clone(files));
    Services {
        read: Some(Box::new(read)),
        read_head: Some(Box::new(read_head)),
        exists: Some(Arc::new(|path: &str| Path::new(path).exists())),
        write: Some(Box::new(move |path: &str, bytes: &[u8]| write(&plain, path, bytes))),
        // Save and Export write from worker threads.
        write_shared: Some(Arc::new(move |path: &str, bytes: &[u8]| write(&shared, path, bytes))),
        write_new: Some(Arc::new(move |path: &str, bytes: &[u8]| write_new(&new, path, bytes))),
        save_write: Some(Arc::new(move |path: &str, bytes: &[u8]| {
            fileio::write_save_file(path, bytes).inspect(|()| save.publish(Path::new(path)))
        })),
        save_stream: Some(Arc::new(move |path: &str, fill: &mut dyn FnMut(&mut dyn Write) -> std::io::Result<()>| {
            fileio::write_save_file_with(path, fill).inspect(|()| stream.publish(Path::new(path)))
        })),
        stream_shared: Some(Arc::new(move |path: &str, fill: &mut dyn FnMut(&mut dyn Write) -> std::io::Result<()>| {
            fileio::write_file_with(path, fill).map_err(|error| error.to_string()).inspect(|()| native.publish(Path::new(path)))
        })),
        ..Services::default()
    }
}
