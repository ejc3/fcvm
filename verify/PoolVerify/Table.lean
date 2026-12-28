import PoolVerify.Spec

/-!
# The table's transitions, for the Rust `Table` to be compared with

`text` is every state three slots reach, keeping one free and keeping two, and what each call of
`slots::Table` makes of it. `table.fnv` holds its number of lines and its FNV-1a digest.
`Axioms.lean` checks on every run that they are this text's, and
`the_table_does_what_the_model_does` in `src/netpool/slots.rs` writes the same text from the
Rust `Table` and checks it against the same file. To see the lines after a change:

    lake env lean --run PoolVerify/Table.lean

A state is its slots (Idle, Building, Ready, Leased, reSetting, Destroying), the ready queue
and the number of claims waiting. Lease numbers are left out: `released` is asked once with the
slot's lease and once with another. A line is `keep state wants,too-many` and then each call's
state afterwards, or `-` where the table refuses it.
-/

namespace Pool.Table
open State

def letter : St → Char
  | .idle => 'I' | .building => 'B' | .ready => 'R' | .leased _ => 'L'
  | .resetting => 'S' | .destroying => 'D'

def key (s : State) : String :=
  String.ofList (s.slots.map fun x => letter x.st) ++ "/" ++
    String.join (s.queue.map toString) ++ "/" ++ toString s.waiting

def leaseOf (s : State) (i : Nat) : Nat :=
  match s.slots[i]? with
  | some { st := .leased l, .. } => l
  | _ => 0

/-- The calls, in the order the Rust test makes them. -/
def calls (s : State) : List (Option State) :=
  let each (f : Nat → Option State) := (List.range s.slots.length).map f
  each s.startBuild ++ each s.built ++
  [s.claim,
   if s.room then some { s with waiting := s.waiting + 1 } else none,
   if s.waiting = 0 then none else some { s with waiting := s.waiting - 1 }] ++
  each (fun i => s.released i (leaseOf s i)) ++ each (fun i => s.released i s.nextLease) ++
  each s.resetDone ++ each s.condemn ++ [some s.condemnReady] ++ each s.destroyed

def line (s : State) : String :=
  let bit (b : Bool) := if b then "1" else "0"
  s!"{s.keep} {key s} {bit s.wantsBuild}{bit s.tooMany} " ++
    " ".intercalate ((calls s).map fun t => (t.map key).getD "-")

/-- Breadth first from `todo`. `fuel` bounds the states visited. -/
def walk : Nat → List State → List String → List String → List String
  | 0, _, _, out => "out of fuel" :: out
  | _, [], _, out => out
  | fuel + 1, s :: todo, seen, out =>
    let (new, seen) := (calls s).filterMap id |>.foldl (init := ([], seen)) fun (new, seen) t =>
      if seen.contains (key t) then (new, seen) else (new ++ [t], key t :: seen)
    walk fuel (todo ++ new) seen (line s :: out)

def text : String :=
  let graph (keep : Nat) :=
    let s := init 3 keep
    (walk 5000 [s] [key s] []).reverse
  "\n".intercalate (graph 1 ++ graph 2) ++ "\n"

/-- What `table.fnv` holds: lines and 64-bit FNV-1a of `text`. -/
def digest : String :=
  let t := text
  let hash : UInt64 := t.toUTF8.foldl (init := 0xcbf29ce484222325) fun h b =>
    (h ^^^ b.toUInt64) * 0x100000001b3
  s!"{t.toList.count '\n'} {hash.toNat}\n"

end Pool.Table

def main : IO Unit := IO.print Pool.Table.text
