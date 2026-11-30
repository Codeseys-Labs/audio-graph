import type { MaterializedNote, NoteSpeakerRef } from "../types";

type NoteFields = Pick<
  MaterializedNote,
  "title" | "body" | "title_speaker_refs" | "blocks"
>;
export const EMPTY_NOTE_LABELS: Readonly<Record<string, string>> =
  Object.freeze({});

export function renderNoteText(
  text: string,
  refs: readonly NoteSpeakerRef[] | undefined,
  labels: Readonly<Record<string, string>> = EMPTY_NOTE_LABELS,
): string {
  if (!refs?.length) return text;
  const scalars = Array.from(text);
  let end = 0;
  const parts: string[] = [];
  for (const r of refs) {
    if (
      !Number.isInteger(r.start) ||
      !Number.isInteger(r.end) ||
      r.start < end ||
      r.end <= r.start ||
      r.end > scalars.length ||
      r.fallback.includes("\n") ||
      scalars.slice(r.start, r.end).join("") !== r.fallback
    )
      return text;
    parts.push(
      scalars.slice(end, r.start).join(""),
      Object.hasOwn(labels, r.k) ? labels[r.k] : r.fallback,
    );
    end = r.end;
  }
  parts.push(scalars.slice(end).join(""));
  return parts.join("");
}

export function displayNote(
  note: NoteFields,
  labels: Readonly<Record<string, string>> = EMPTY_NOTE_LABELS,
) {
  return {
    title: renderNoteText(note.title, note.title_speaker_refs, labels),
    body: note.blocks?.length
      ? note.blocks
          .filter((b) => b.valid_until_ms == null)
          .map((b) => renderNoteText(b.text, b.speaker_refs, labels))
          .join("\n\n")
      : note.body,
  };
}
