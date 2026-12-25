use std::borrow::Cow;
use std::fmt;

/// Метка подтверждает, что модель видела эту версию файла; она не защищает от подбора.
/// 24 бита оставляют случайному совпадению с устаревшей меткой шанс 1 к 16 миллионам,
/// а в запросе к модели метка стоит около трёх токенов.
pub(crate) const LABEL_HEX_LEN: usize = 6;

/// Индекс строк точного UTF-8 снимка. Хранит байтовые границы и отпечаток снимка.
#[derive(Debug)]
pub struct Hashline<'text> {
    text: &'text str,
    boundaries: Vec<usize>,
    digest: blake3::Hash,
}

/// Ссылка на строку в конкретной версии текста. Её выдаёт [`Hashline::lines`].
/// Текстовая метка имеет вид `номер#хеш` с 6 строчными шестнадцатеричными цифрами.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HashlineRef {
    number: usize,
    digest: blake3::Hash,
}

impl HashlineRef {
    /// Номер строки, начиная с 1.
    pub fn number(self) -> usize {
        self.number
    }
}

impl fmt::Display for HashlineRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let digest = self.digest.to_hex();
        write!(formatter, "{}#{}", self.number, &digest[..LABEL_HEX_LEN])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HashlineLine<'text> {
    pub reference: HashlineRef,
    /// Исходные байты строки, включая окончание, если оно есть.
    pub text: &'text str,
}

/// Буквальная замена включительного диапазона полных строк.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HashlineReplacement<'replacement> {
    pub first: HashlineRef,
    pub last: HashlineRef,
    /// Заменяет все байты диапазона, включая окончания строк. Пустая строка удаляет диапазон.
    /// Окончания строк не добавляются автоматически, в том числе перед следующей строкой.
    pub new: &'replacement str,
}

/// Индексы правок в ошибках отсчитываются с 0 в порядке входного списка.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HashlineError {
    /// Границы перепутаны либо диапазон выходит за конец текста.
    InvalidRange { index: usize },
    /// Ссылка не соответствует текущему снимку.
    StaleReference { index: usize, line: usize },
    /// Диапазоны двух правок содержат общую строку.
    OverlappingRanges { first: usize, second: usize },
}

impl fmt::Display for HashlineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidRange { index } => write!(formatter, "invalid line range in edit {index}"),
            Self::StaleReference { index, line } => {
                write!(formatter, "stale reference to line {line} in edit {index}")
            }
            Self::OverlappingRanges { first, second } => {
                write!(
                    formatter,
                    "overlapping line ranges in edits {first} and {second}"
                )
            }
        }
    }
}

impl std::error::Error for HashlineError {}

impl<'text> Hashline<'text> {
    /// Делит текст по LF: CRLF остаётся целиком в строке, одиночный CR считается текстом.
    /// В пустом тексте нет строк. Завершающий LF не создаёт дополнительную пустую строку.
    pub fn new(text: &'text str) -> Self {
        let boundaries = std::iter::once(0)
            .chain(text.split_inclusive('\n').scan(0, |offset, line| {
                *offset += line.len();
                Some(*offset)
            }))
            .collect();
        Self {
            text,
            boundaries,
            digest: blake3::hash(text.as_bytes()),
        }
    }

    /// Возвращает строки с проверяемыми ссылками в порядке исходного текста.
    pub fn lines(&self) -> impl ExactSizeIterator<Item = HashlineLine<'text>> + '_ {
        self.boundaries
            .windows(2)
            .enumerate()
            .map(|(index, bounds)| HashlineLine {
                reference: self.reference(index + 1),
                text: &self.text[bounds[0]..bounds[1]],
            })
    }

    /// Проверяет текстовую метку относительно этого снимка и возвращает полную ссылку.
    /// Некорректная или устаревшая метка, в том числе номер вне снимка, даёт `None`.
    /// Метка привязана к байтам текста и номеру строки. Одинаковые снимки разных файлов
    /// дают одинаковые метки; привязку файла проверяет публикация с `FileSnapshot`.
    pub fn resolve_label(&self, label: &str) -> Option<HashlineRef> {
        let reference = HashlineRef::parse_snapshot(self.digest, label)?;
        (reference.number < self.boundaries.len()).then_some(reference)
    }

    /// Проверяет включительные диапазоны, обе ссылки каждой правки и отсутствие пересечений.
    /// Все ссылки должны соответствовать полному снимку, включая байты вне диапазонов.
    pub fn validate(&self, changes: &[HashlineReplacement<'_>]) -> Result<(), HashlineError> {
        self.plan(changes).map(|_| ())
    }

    /// Проверяет и применяет все правки к одному снимку, сохраняя байты вне диапазонов.
    /// При ошибке результат не формируется; при пустом списке возвращается исходный текст.
    pub fn apply(
        &self,
        changes: &[HashlineReplacement<'_>],
    ) -> Result<Cow<'text, str>, HashlineError> {
        if changes.is_empty() {
            return Ok(Cow::Borrowed(self.text));
        }

        let planned = self.plan(changes)?;
        let mut result = String::with_capacity(self.text.len());
        let mut cursor = 0;
        for edit in planned {
            result.push_str(&self.text[cursor..edit.start]);
            result.push_str(edit.new);
            cursor = edit.end;
        }
        result.push_str(&self.text[cursor..]);
        Ok(Cow::Owned(result))
    }

    fn reference(&self, number: usize) -> HashlineRef {
        HashlineRef::for_snapshot(self.digest, number)
    }

    fn plan<'replacement>(
        &self,
        changes: &[HashlineReplacement<'replacement>],
    ) -> Result<Vec<PlannedEdit<'replacement>>, HashlineError> {
        let mut planned = Vec::with_capacity(changes.len());
        for (index, change) in changes.iter().enumerate() {
            let first = change.first.number;
            let last = change.last.number;
            if first == 0 || first > last || last >= self.boundaries.len() {
                return Err(HashlineError::InvalidRange { index });
            }
            for reference in [change.first, change.last] {
                if reference != self.reference(reference.number) {
                    return Err(HashlineError::StaleReference {
                        index,
                        line: reference.number,
                    });
                }
            }
            planned.push(PlannedEdit {
                index,
                start: self.boundaries[first - 1],
                end: self.boundaries[last],
                new: change.new,
            });
        }

        planned.sort_unstable_by_key(|edit| (edit.start, edit.index));
        for pair in planned.windows(2) {
            if pair[0].end > pair[1].start {
                return Err(HashlineError::OverlappingRanges {
                    first: pair[0].index,
                    second: pair[1].index,
                });
            }
        }
        Ok(planned)
    }
}

impl HashlineRef {
    pub(crate) fn for_snapshot(digest: blake3::Hash, number: usize) -> Self {
        Self {
            number,
            digest: blake3::keyed_hash(digest.as_bytes(), &(number as u64).to_le_bytes()),
        }
    }

    pub(crate) fn parse_snapshot(digest: blake3::Hash, label: &str) -> Option<Self> {
        let (number, hash) = label.split_once('#')?;
        if number.starts_with(['0', '+']) || hash.len() != LABEL_HEX_LEN {
            return None;
        }
        let reference = Self::for_snapshot(digest, number.parse().ok()?);
        (hash == &reference.digest.to_hex()[..LABEL_HEX_LEN]).then_some(reference)
    }
}

struct PlannedEdit<'replacement> {
    index: usize,
    start: usize,
    end: usize,
    new: &'replacement str,
}
