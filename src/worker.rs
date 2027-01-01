use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread::{self, JoinHandle};

use prismer::{Backend, Features as Supports, Prism};

use crate::types::{respond_unavailable, Features, Info, Message, Outcome, Reply, Voice};

const STOPPED: &str = "speech worker stopped";

pub struct Handle {
	tx: Sender<Message>,
}

impl Handle {
	pub fn send(&self, message: Message) -> Result<(), String> {
		self.tx.send(message).map_err(|_| STOPPED.to_string())
	}

	pub fn ask<T>(&self, make: impl FnOnce(Reply<T>) -> Message) -> Result<T, String> {
		let (reply, rx) = channel();
		self.send(make(reply))?;
		rx.recv().map_err(|_| STOPPED.to_string())
	}
}

pub fn spawn() -> Handle {
	start().0
}

fn start() -> (Handle, JoinHandle<()>) {
	let (tx, rx) = channel();
	let thread = thread::spawn(move || run(rx));
	(Handle { tx }, thread)
}

fn run(rx: Receiver<Message>) {
	let prism = Prism::new().ok();
	let backend = prism.as_ref().and_then(|p| p.create_best().ok());
	for message in rx {
		match backend.as_ref() {
			Some(backend) => handle(backend, message),
			None => respond_unavailable(message),
		}
	}
}

fn handle(backend: &Backend, message: Message) {
	match message {
		Message::Speak { text, interrupt } => {
			let result = match (backend.supports(Supports::OUTPUT), interrupt) {
				(true, true) => backend.output_interrupting(&text),
				(true, false) => backend.output(&text),
				(false, true) => backend.speak_interrupting(&text),
				(false, false) => backend.speak(&text),
			};
			if let Err(err) = result {
				log::warn!("prism speak failed: {err}");
			}
		}
		Message::Stop => {
			if let Err(err) = backend.stop() {
				log::warn!("prism stop failed: {err}");
			}
		}
		Message::Info { reply } => drop(reply.send(info(backend))),
		Message::Voices { reply } => drop(reply.send(voices(backend))),
		Message::SetVoice { id, reply } => drop(reply.send(apply(backend.set_voice(id)))),
		Message::SetRate { value, reply } => drop(reply.send(apply(backend.set_rate(value)))),
		Message::SetPitch { value, reply } => drop(reply.send(apply(backend.set_pitch(value)))),
		Message::SetVolume { value, reply } => drop(reply.send(apply(backend.set_volume(value)))),
	}
}

fn apply(result: prismer::Result<()>) -> Outcome {
	result.map_err(|err| err.to_string())
}

fn info(backend: &Backend) -> Info {
	Info {
		available: true,
		backend: Some(backend.name().to_owned()),
		features: Features {
			voice: backend.supports(Supports::SET_VOICE),
			rate: backend.supports(Supports::SET_RATE),
			pitch: backend.supports(Supports::SET_PITCH),
			volume: backend.supports(Supports::SET_VOLUME),
		},
	}
}

fn voices(backend: &Backend) -> Vec<Voice> {
	if backend.supports(Supports::REFRESH_VOICES) {
		let _ = backend.refresh_voices();
	}
	(0..backend.voice_count().unwrap_or_default())
		.filter_map(|id| {
			let name = backend.voice_name(id).ok()?;
			Some(Voice { id, name, language: backend.voice_language(id).ok() })
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::types::Message;
	use prismer::{CustomBackend, Error, RegistryBuilder};

	struct UnreadableLanguage;

	impl CustomBackend for UnreadableLanguage {
		const FEATURES: Supports = Supports::SPEAK
			.union(Supports::COUNT_VOICES)
			.union(Supports::GET_VOICE_NAME)
			.union(Supports::GET_VOICE_LANGUAGE);

		fn speak(&mut self, _text: &str, _interrupt: bool) -> prismer::Result<()> {
			Ok(())
		}

		fn voice_count(&mut self) -> prismer::Result<usize> {
			Ok(2)
		}

		fn voice_name(&mut self, index: usize) -> prismer::Result<String> {
			Ok(format!("voice {index}"))
		}

		fn voice_language(&mut self, index: usize) -> prismer::Result<String> {
			if index == 0 { Err(Error::VoiceNotFound) } else { Ok("en-US".into()) }
		}
	}

	#[test]
	fn a_voice_with_an_unreadable_language_is_still_listed() {
		let mut builder = RegistryBuilder::new().unwrap();
		let id = builder.add_backend("Unreadable language", 10, || Some(UnreadableLanguage)).unwrap();
		let registry = builder.build().unwrap();
		let prism = Prism::builder().registry(&registry).build().unwrap();
		let list = voices(&prism.create(id).unwrap());
		let found: Vec<_> = list.iter().map(|v| (v.id, v.name.as_str(), v.language.as_deref())).collect();
		assert_eq!(found, [(0, "voice 0", None), (1, "voice 1", Some("en-US"))]);
	}

	#[test]
	fn info_answers_and_the_thread_exits_when_the_handle_drops() {
		let (handle, thread) = start();
		let info = handle.ask(|reply| Message::Info { reply }).unwrap();
		assert_eq!(info.available, info.backend.is_some());
		if info.available {
			handle.send(Message::Speak { text: "test".into(), interrupt: true }).unwrap();
			handle.send(Message::Stop).unwrap();
		}
		drop(handle);
		thread.join().unwrap();
	}
}
