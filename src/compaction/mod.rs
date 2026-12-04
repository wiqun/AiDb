//! 协同压实 (`Compaction`) 组件.

pub mod job;
pub mod merging_iter;
mod output_writer;
pub mod picker;
pub mod processor;

pub use job::{CompactionExecutionContext, CompactionJob, CompactionOutput};
pub use merging_iter::{LevelConcatIterator, MergingIterator};
pub use output_writer::build_file_meta;
pub use picker::{CompactionPicker, CompactionReason, CompactionTask, SubcompactionRange};
pub use processor::{KeyMergeProcessor, KeyProcessOutcome, ProcessedEntry};
