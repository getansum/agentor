use std::io;
use std::path::Path;

use futures_util::{StreamExt, stream};
use tokio::{sync::Semaphore, task};

use crate::{ReadOptions, ReadResult, Workspace};

const MAX_BATCH_READS: usize = 4;
static BATCH_READ_SLOTS: Semaphore = Semaphore::const_new(MAX_BATCH_READS);

impl Workspace {
    /// Максимальное число путей в одном вызове [`Workspace::read_batch`].
    pub const MAX_READ_BATCH_SIZE: usize = 32;

    /// Читает явный список файлов через [`Workspace::read`] с одинаковыми `options`.
    /// Лимиты выдачи применяются к каждому файлу отдельно. Результат на каждой
    /// позиции соответствует входному пути, в том числе при повторах и ошибках.
    /// Пустой список возвращает пустой результат. Слишком большой список возвращает
    /// `InvalidInput` до открытия файлов.
    ///
    /// Требует среду выполнения Tokio. Не более четырёх блокирующих чтений
    /// одновременно передаются в Tokio суммарно по всем вызовам этого метода.
    /// При отмене (сбросе future) новые чтения не передаются. Уже переданные
    /// чтения могут завершиться без ожидающего результата и удерживают слот
    /// до завершения. Частичные результаты не возвращаются.
    pub async fn read_batch(
        &self,
        paths: &[impl AsRef<Path>],
        options: ReadOptions,
    ) -> io::Result<Vec<io::Result<ReadResult>>> {
        if paths.len() > Self::MAX_READ_BATCH_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many paths in read batch",
            ));
        }

        let paths: Vec<_> = paths
            .iter()
            .map(|path| path.as_ref().to_path_buf())
            .collect();
        let results = stream::iter(paths).map(|path| async move {
            let slot = BATCH_READ_SLOTS.acquire().await.map_err(io::Error::other)?;
            let workspace = self.clone();
            task::spawn_blocking(move || {
                let _slot = slot;
                workspace.read(path, options)
            })
            .await
            .map_err(io::Error::other)?
        });

        Ok(results.buffered(MAX_BATCH_READS).collect().await)
    }
}
