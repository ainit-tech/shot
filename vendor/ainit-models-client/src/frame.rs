//! A message on the pipe: one line of JSON-RPC 2.0 in UTF-8, ended by `\n`, and right after it as
//! many bytes as the line names in `attached` at the top of its `params` or its `result`, if it
//! names any (`docs/protocol.md`, section 2). That is how the picture of a window and sound go,
//! without base64. `attached` anywhere deeper is data like any other, and no bytes follow for it.

use std::io::{self, BufRead, Write};

use serde_json::{Map, Value};

/// The longest line taken: a message without its bytes is never near it. A longer one is a peer
/// gone wrong, and reading it whole would take memory without end.
pub const MOST_LINE: usize = 16 << 20;
/// The most bytes a message may carry: the picture of a window on a monitor of 8K is a quarter of
/// it.
pub const MOST_ATTACHED: usize = 512 << 20;

/// The name of the field that says how many bytes follow the line.
const ATTACHED: &str = "attached";

/// A message and the bytes that came with it.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// The message, without its `attached`: [`Frame::attached`] says it.
    pub message: Value,
    pub attached: Vec<u8>,
}

impl Frame {
    /// A message with no bytes after it.
    pub fn new(message: Value) -> Frame {
        Frame {
            message,
            attached: Vec::new(),
        }
    }

    /// A message with bytes after it: its `params` or its `result` names how many.
    pub fn with(message: Value, attached: Vec<u8>) -> Frame {
        Frame { message, attached }
    }
}

/// Writes a message as one line and its bytes after it. The count of the bytes goes into
/// `attached` of its `params` or its `result`, whichever of them it has; a message with bytes and
/// neither is refused, and so is one that names `attached` itself, which only this writes. All is
/// checked before a byte is written: a refused frame leaves the pipe as it was.
pub fn write(to: &mut impl Write, frame: &Frame) -> io::Result<()> {
    let line = encode(frame)?;
    to.write_all(&line)?;
    to.write_all(&frame.attached)?;
    to.flush()
}

/// The line of a frame, with its `\n`, or why the frame can't go: it names `attached` itself, its
/// bytes have no `params` or `result` to be counted in, or it is past the limits — a line longer
/// than [`MOST_LINE`], more bytes than [`MOST_ATTACHED`]. Such a frame is the sender's mistake, not
/// the pipe's.
pub fn encode(frame: &Frame) -> io::Result<Vec<u8>> {
    let mut message = frame.message.clone();
    if let Some(place) = body_mut(&mut message) {
        if place.contains_key(ATTACHED) {
            return Err(invalid(
                "a message names `attached` itself: only the writer of frames does",
            ));
        }
        if !frame.attached.is_empty() {
            place.insert(ATTACHED.into(), Value::from(frame.attached.len()));
        }
    } else if !frame.attached.is_empty() {
        return Err(invalid(
            "bytes go only with a message that has `params` or `result`",
        ));
    }
    if frame.attached.len() > MOST_ATTACHED {
        return Err(invalid("more bytes than a message may carry"));
    }
    // serde_json escapes every control character in a string, so the line has no `\n` but its end.
    let mut line = serde_json::to_vec(&message).map_err(|error| invalid(&error.to_string()))?;
    if line.len() > MOST_LINE {
        return Err(invalid("a line longer than any message may be"));
    }
    line.push(b'\n');
    Ok(line)
}

/// Reads the next message and its bytes, or nothing where the other end closed between messages.
/// A message cut short, a line that isn't JSON or a count past the limits is an error: the pipe
/// can't be read further, as where the next message starts is lost.
pub fn read(from: &mut impl BufRead) -> io::Result<Option<Frame>> {
    let Some(line) = read_line(from)? else {
        return Ok(None);
    };
    let mut message: Value = serde_json::from_slice(&line)
        .map_err(|error| invalid(&format!("a line that isn't JSON: {error}")))?;
    let count = match body_mut(&mut message).and_then(|place| place.remove(ATTACHED)) {
        None => 0,
        Some(count) => count
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| *count <= MOST_ATTACHED)
            .ok_or_else(|| invalid("`attached` isn't a count of bytes a message may carry"))?,
    };
    let mut attached = vec![0; count];
    from.read_exact(&mut attached)?;
    Ok(Some(Frame { message, attached }))
}

/// The line up to `\n`, without it; nothing if the other end closed before its first byte.
fn read_line(from: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = match from.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the pipe closed in the middle of a message",
                ))
            };
        }
        let (taken, ended) = match available.iter().position(|byte| *byte == b'\n') {
            Some(end) => (end + 1, true),
            None => (available.len(), false),
        };
        line.extend_from_slice(&available[..taken]);
        from.consume(taken);
        if line.len() > MOST_LINE + 1 {
            return Err(invalid("a line longer than any message"));
        }
        if ended {
            line.pop();
            return Ok(Some(line));
        }
    }
}

/// The object a message's bytes are named in: its `params`, or else its `result`.
fn body_mut(message: &mut Value) -> Option<&mut Map<String, Value>> {
    let message = message.as_object_mut()?;
    let key = if message.get("params").is_some_and(Value::is_object) {
        "params"
    } else {
        "result"
    };
    message.get_mut(key)?.as_object_mut()
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use serde_json::json;

    use super::*;

    fn written(frames: &[Frame]) -> Vec<u8> {
        let mut out = Vec::new();
        for frame in frames {
            write(&mut out, frame).unwrap();
        }
        out
    }

    #[test]
    fn a_message_without_bytes_is_one_line() {
        let frame = Frame::new(
            json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": {"api": "1.0"}}),
        );
        let out = written(std::slice::from_ref(&frame));
        assert_eq!(out.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(out.last(), Some(&b'\n'));
        assert_eq!(read(&mut Cursor::new(out)).unwrap(), Some(frame));
    }

    #[test]
    fn bytes_follow_the_line_that_counts_them() {
        let picture = vec![7_u8; 4 * 3 * 2];
        let frame = Frame::with(
            json!({"jsonrpc": "2.0", "id": 7, "method": "call", "params": {"task": "find_blocks/1", "width": 3, "height": 2}}),
            picture.clone(),
        );
        let out = written(std::slice::from_ref(&frame));
        let line_end = out.iter().position(|byte| *byte == b'\n').unwrap();
        let line: Value = serde_json::from_slice(&out[..line_end]).unwrap();
        assert_eq!(line["params"]["attached"], json!(picture.len()));
        assert_eq!(&out[line_end + 1..], &picture[..]);
        assert_eq!(read(&mut Cursor::new(out)).unwrap(), Some(frame));
    }

    #[test]
    fn a_result_carries_bytes_too() {
        let frame = Frame::with(
            json!({"jsonrpc": "2.0", "id": 4, "result": {"audio": "pcm16"}}),
            vec![1, 2, 3],
        );
        assert_eq!(
            read(&mut Cursor::new(written(std::slice::from_ref(&frame)))).unwrap(),
            Some(frame)
        );
    }

    #[test]
    fn attached_deeper_in_the_data_brings_no_bytes() {
        // The status names sizes of gigabytes: none of them is a frame's count.
        let frame = Frame::new(
            json!({"jsonrpc": "2.0", "id": 2, "result": {"store": {"attached": 1_612_000_000_u64, "size": 1_612_000_000_u64}}}),
        );
        let mut stream = Cursor::new(written(&[
            frame.clone(),
            Frame::new(json!({"jsonrpc": "2.0", "method": "status", "params": {}})),
        ]));
        assert_eq!(read(&mut stream).unwrap(), Some(frame));
        assert!(
            read(&mut stream).unwrap().is_some(),
            "the next message is where it should be"
        );
        assert_eq!(read(&mut stream).unwrap(), None);
    }

    #[test]
    fn a_new_line_inside_a_string_stays_inside_its_line() {
        let frame = Frame::new(
            json!({"jsonrpc": "2.0", "id": 3, "method": "call", "params": {"text": "Иван\nПетров\r\n"}}),
        );
        let mut stream = Cursor::new(written(&[frame.clone(), frame.clone()]));
        assert_eq!(read(&mut stream).unwrap(), Some(frame.clone()));
        assert_eq!(read(&mut stream).unwrap(), Some(frame));
    }

    #[test]
    fn messages_read_one_after_another_from_small_pieces() {
        let frames = vec![
            Frame::with(
                json!({"jsonrpc": "2.0", "id": 1, "method": "call", "params": {"x": 1}}),
                (0..=255).collect(),
            ),
            Frame::new(json!({"jsonrpc": "2.0", "method": "cancel", "params": {"id": 1}})),
        ];
        let bytes = written(&frames);
        // A reader that gives three bytes at a time, as a pipe may.
        let mut stream = io::BufReader::with_capacity(3, Cursor::new(bytes));
        for frame in &frames {
            assert_eq!(read(&mut stream).unwrap().as_ref(), Some(frame));
        }
        assert_eq!(read(&mut stream).unwrap(), None);
    }

    #[test]
    fn only_the_writer_names_attached() {
        let frame = Frame::new(
            json!({"jsonrpc": "2.0", "id": 1, "method": "call", "params": {"attached": 3}}),
        );
        assert_eq!(
            write(&mut Vec::new(), &frame).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let lost = Frame::with(json!({"jsonrpc": "2.0", "method": "cancel"}), vec![1]);
        assert_eq!(
            write(&mut Vec::new(), &lost).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn a_message_cut_short_is_an_error_and_a_close_between_messages_is_not() {
        let bytes = written(&[Frame::with(
            json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
            vec![9; 10],
        )]);
        let cut = &bytes[..bytes.len() - 4];
        assert_eq!(
            read(&mut Cursor::new(cut)).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let line_only = &bytes[..bytes.iter().position(|byte| *byte == b'\n').unwrap()];
        assert_eq!(
            read(&mut Cursor::new(line_only)).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(read(&mut Cursor::new(Vec::new())).unwrap(), None);
    }

    #[test]
    fn counts_and_lines_past_the_limits_are_refused() {
        let too_many = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"attached\":{}}}}}\n",
            MOST_ATTACHED + 1
        );
        assert_eq!(
            read(&mut Cursor::new(too_many)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let not_a_count = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"attached\":-1}}\n";
        assert_eq!(
            read(&mut Cursor::new(not_a_count)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let long = Frame::new(
            json!({"jsonrpc": "2.0", "id": 1, "method": "call", "params": {"text": "x".repeat(MOST_LINE)}}),
        );
        assert_eq!(
            encode(&long).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
            "a line past the limit isn't written"
        );
        let endless = vec![b' '; MOST_LINE + 2];
        assert_eq!(
            read(&mut Cursor::new(endless)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read(&mut Cursor::new("not json\n")).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
