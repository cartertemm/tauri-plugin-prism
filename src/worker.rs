use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use prismer::{Backend, BackendId, Features as Supports, Prism, PrismBuilder};

use crate::types::{respond_unavailable, Features, Info, Message, Outcome, Reply, Voice};

const STOPPED: &str = "speech worker stopped";

enum Event {
	Request(Message),
	AvailabilityChanged,
}

pub struct Handle {
	tx: Arc<Sender<Event>>,
}

impl Handle {
	pub fn send(&self, message: Message) -> Result<(), String> {
		self.tx.send(Event::Request(message)).map_err(|_| STOPPED.to_string())
	}

	pub fn ask<T>(&self, make: impl FnOnce(Reply<T>) -> Message) -> Result<T, String> {
		let (reply, rx) = channel();
		self.send(make(reply))?;
		rx.recv().map_err(|_| STOPPED.to_string())
	}
}

pub fn spawn() -> Handle {
	start(Prism::builder()).0
}

fn start(builder: PrismBuilder) -> (Handle, JoinHandle<()>) {
	let (tx, rx) = channel();
	let tx = Arc::new(tx);
	// A strong sender here would keep the worker's channel open after the handle drops.
	let notify = Arc::downgrade(&tx);
	let builder = builder.on_availability(move |_| {
		if let Some(tx) = notify.upgrade() {
			let _ = tx.send(Event::AvailabilityChanged);
		}
	});
	let thread = thread::spawn(move || run(rx, builder));
	(Handle { tx }, thread)
}

fn run(rx: Receiver<Event>, builder: PrismBuilder) {
	let mut speech = builder.build().ok().map(Speech::new);
	for event in rx {
		match (speech.as_mut(), event) {
			(Some(speech), Event::Request(message)) => speech.respond(message),
			(Some(speech), Event::AvailabilityChanged) => speech.select_best(),
			(None, Event::Request(message)) => respond_unavailable(message),
			(None, Event::AvailabilityChanged) => {}
		}
	}
}

#[derive(Default)]
struct Settings {
	rate: Option<f32>,
	pitch: Option<f32>,
	volume: Option<f32>,
}

impl Settings {
	fn restore(&self, backend: &Backend) {
		let restored = [
			self.rate.filter(|_| backend.supports(Supports::SET_RATE)).map(|value| backend.set_rate(value)),
			self.pitch.filter(|_| backend.supports(Supports::SET_PITCH)).map(|value| backend.set_pitch(value)),
			self.volume.filter(|_| backend.supports(Supports::SET_VOLUME)).map(|value| backend.set_volume(value)),
		];
		for err in restored.into_iter().flatten().filter_map(Result::err) {
			log::warn!("prism setting not restored: {err}");
		}
	}
}

struct Speech {
	prism: Prism,
	current: Option<(BackendId, Backend)>,
	settings: Settings,
}

impl Speech {
	fn new(prism: Prism) -> Self {
		let mut speech = Self { prism, current: None, settings: Settings::default() };
		speech.select_best();
		speech
	}

	fn select_best(&mut self) {
		for id in self.prism.backends().iter().map(|info| info.id()) {
			if matches!(&self.current, Some((current, backend)) if *current == id && backend.supports(Supports::AVAILABLE))
			{
				return;
			}
			if let Some(backend) = self.create(id) {
				self.settings.restore(&backend);
				self.current = Some((id, backend));
				return;
			}
		}
		self.current = None;
	}

	fn create(&self, id: BackendId) -> Option<Backend> {
		let backend = self.prism.create_uninitialized(id).ok()?;
		if backend.features().contains(Supports::EXPLICIT_SELECTION_ONLY) {
			return None;
		}
		backend.initialize().ok()
	}

	fn respond(&mut self, message: Message) {
		match &self.current {
			Some((_, backend)) => handle(backend, &mut self.settings, message),
			None => respond_unavailable(message),
		}
	}
}

fn handle(backend: &Backend, settings: &mut Settings, message: Message) {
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
		Message::SetRate { value, reply } => {
			drop(reply.send(remember(&mut settings.rate, value, backend.set_rate(value))))
		}
		Message::SetPitch { value, reply } => {
			drop(reply.send(remember(&mut settings.pitch, value, backend.set_pitch(value))))
		}
		Message::SetVolume { value, reply } => {
			drop(reply.send(remember(&mut settings.volume, value, backend.set_volume(value))))
		}
	}
}

fn apply(result: prismer::Result<()>) -> Outcome {
	result.map_err(|err| err.to_string())
}

fn remember(setting: &mut Option<f32>, value: f32, result: prismer::Result<()>) -> Outcome {
	if result.is_ok() {
		*setting = Some(value);
	}
	apply(result)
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
	use prismer::{CustomBackend, Error, Registry, RegistryBuilder};
	use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
	use std::sync::Mutex;
	use std::time::{Duration, Instant};

	const ABOVE_BUILT_INS: u32 = 1000;
	const SWITCH_TIMEOUT: Duration = Duration::from_secs(10);

	#[derive(Default)]
	struct State {
		unavailable: AtomicBool,
		initialized: AtomicUsize,
		rate: Mutex<Option<f32>>,
	}

	struct Switchable(Arc<State>);

	impl CustomBackend for Switchable {
		const FEATURES: Supports = Supports::SPEAK.union(Supports::SET_RATE);

		fn is_available(&mut self) -> bool {
			!self.0.unavailable.load(Ordering::SeqCst)
		}

		fn initialize(&mut self) -> prismer::Result<()> {
			if !self.is_available() {
				return Err(Error::BackendNotAvailable);
			}
			self.0.initialized.fetch_add(1, Ordering::SeqCst);
			Ok(())
		}

		fn speak(&mut self, _text: &str, _interrupt: bool) -> prismer::Result<()> {
			Ok(())
		}

		fn set_rate(&mut self, rate: f32) -> prismer::Result<()> {
			*self.0.rate.lock().unwrap() = Some(rate);
			Ok(())
		}
	}

	struct ExplicitOnly;

	impl CustomBackend for ExplicitOnly {
		const FEATURES: Supports = Supports::SPEAK.union(Supports::EXPLICIT_SELECTION_ONLY);

		fn speak(&mut self, _text: &str, _interrupt: bool) -> prismer::Result<()> {
			Ok(())
		}
	}

	fn switchable_registry() -> (Arc<State>, Registry) {
		let reader = Arc::new(State::default());
		let engine = Arc::new(State::default());
		let mut builder = RegistryBuilder::new().unwrap();
		builder.add_backend("Engine", ABOVE_BUILT_INS, move || Some(Switchable(engine.clone()))).unwrap();
		let state = reader.clone();
		builder.add_backend("Reader", ABOVE_BUILT_INS + 1, move || Some(Switchable(state.clone()))).unwrap();
		builder.add_backend("Explicit", ABOVE_BUILT_INS + 2, || Some(ExplicitOnly)).unwrap();
		(reader, builder.build().unwrap())
	}

	fn wait_for_backend(handle: &Handle, name: &str) {
		let deadline = Instant::now() + SWITCH_TIMEOUT;
		while handle.ask(|reply| Message::Info { reply }).unwrap().backend.as_deref() != Some(name) {
			assert!(Instant::now() < deadline, "never switched to {name}");
			thread::sleep(Duration::from_millis(5));
		}
	}

	#[test]
	fn speech_follows_a_screen_reader_and_keeps_the_rate() {
		let (reader, registry) = switchable_registry();
		reader.unavailable.store(true, Ordering::SeqCst);
		let builder = Prism::builder().registry(&registry).poll_interval(Duration::from_millis(5)).debounce_samples(1);
		let (handle, thread) = start(builder);
		wait_for_backend(&handle, "Engine");
		handle.ask(|reply| Message::SetRate { value: 0.8, reply }).unwrap().unwrap();
		reader.unavailable.store(false, Ordering::SeqCst);
		wait_for_backend(&handle, "Reader");
		assert_eq!(*reader.rate.lock().unwrap(), Some(0.8));
		reader.unavailable.store(true, Ordering::SeqCst);
		wait_for_backend(&handle, "Engine");
		drop(handle);
		thread.join().unwrap();
	}

	#[test]
	fn selecting_again_keeps_a_backend_that_is_still_best() {
		let (reader, registry) = switchable_registry();
		let mut speech = Speech::new(Prism::builder().registry(&registry).build().unwrap());
		speech.select_best();
		assert_eq!(reader.initialized.load(Ordering::SeqCst), 1);
	}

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
			if index == 0 {
				Err(Error::VoiceNotFound)
			} else {
				Ok("en-US".into())
			}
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
		let (handle, thread) = start(Prism::builder());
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
