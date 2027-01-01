import MoveVerify.Spec

/-!
# The document's answers, for the Rust to be compared with

`text` is what each request makes of every small document, for every epoch up to one past the next,
every attempt, and a VM that is the document's (`id` 0) or is not. `table.fnv` holds its number of lines and its FNV-1a digest. `Axioms.lean`
checks that they are this text's, and `the_document_does_what_the_model_does` in
`src/proxy/document.rs` writes the same text from the Rust and checks it against the same file. To
see the lines after a change:

    lake env lean --run MoveVerify/Table.lean

A line is `epoch holder ended; id asked attempt: claim finish`, each answer the document afterwards
as `epoch/holder/ended`, or `-`.
-/

namespace Move.Table

def key (d : Doc) : String := s!"{d.epoch}/{d.holder}/{d.ended}"

def answer : Option Doc → String
  | some d => key d
  | none => "-"

def lines : List String :=
  [1, 2, 3, 4].flatMap fun epoch => [0, 1, 2].flatMap fun holder =>
  [false, true].flatMap fun ended => (List.range (epoch + 3)).flatMap fun asked =>
  [0, 1, 2].flatMap fun attempt => [0, 1].map fun id =>
  let d : Doc := { epoch, holder, ended }
  let (claim, finish) := (answer (d.claim id asked attempt), answer (d.finish id asked attempt))
  s!"{epoch} {holder} {ended}; {id} {asked} {attempt}: {claim} {finish}\n"

def text : String := String.join lines

/-- What `table.fnv` holds: lines and 64-bit FNV-1a of `text`. -/
def digest : String :=
  let t := text
  let hash : UInt64 := t.toUTF8.foldl (init := 0xcbf29ce484222325) fun h b =>
    (h ^^^ b.toUInt64) * 0x100000001b3
  s!"{t.toList.count '\n'} {hash.toNat}\n"

end Move.Table

def main (args : List String) : IO Unit :=
  IO.print (if args.isEmpty then Move.Table.text else Move.Table.digest)
