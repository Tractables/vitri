#include "cadical_shim.h"

#include <cadical.hpp>

#include <algorithm>
#include <cstdlib>
#include <new>
#include <vector>

namespace {

// Adapts CaDiCaL's abstract Terminator to a C callback. CaDiCaL polls this
// between rounds/phases, so a deadline expressed here bounds a runaway pass
// without needing to interrupt the solver from another thread.
struct FnTerminator final : public CaDiCaL::Terminator {
  cadical_shim_terminate_cb cb;
  void *state;
  FnTerminator (cadical_shim_terminate_cb c, void *s) : cb (c), state (s) {}
  bool terminate () override { return cb (state); }
};

// Adapts CaDiCaL's abstract ClauseIterator to a C callback. The vector is
// handed over as a pointer/length pair and is only valid for the call.
struct FnClauseIterator final : public CaDiCaL::ClauseIterator {
  cadical_shim_clause_cb cb;
  void *state;
  FnClauseIterator (cadical_shim_clause_cb c, void *s) : cb (c), state (s) {}
  bool clause (const std::vector<int> &c) override {
    return cb (state, c.data (), static_cast<int> (c.size ()));
  }
};

// The handle owns the terminator adapter so the Rust side only has to keep its
// own callback state alive, not a second C++ object.
struct Wrapper {
  CaDiCaL::Solver solver;
  FnTerminator *terminator = nullptr;
  ~Wrapper () { delete terminator; }
};

inline Wrapper *unwrap (cadical_shim_solver *s) {
  return reinterpret_cast<Wrapper *> (s);
}

// The model enumerator behind `cadical_shim_enumerate`. It observes every
// variable it is given, keeps a copy of the trail with the start of each
// decision level, and rejects each complete model by adding the negation of
// its decision literals, the first literal of each level. Unit propagation
// from those decisions gives back the whole model, so each blocking clause
// removes that model and no other, and the count is exact once the solve
// ends unsatisfiable. A model with no decision is the only one left: it is
// accepted, and the solve ends satisfiable.
struct Enumerator final : public CaDiCaL::ExternalPropagator,
                          public CaDiCaL::Terminator {
  std::vector<int> trail, value;
  std::vector<size_t> starts;
  std::vector<int> pending;
  size_t pos = 0;
  bool has_pending = false;
  unsigned long long models = 0, literals = 0;
  unsigned long long max_models, max_literals;
  int stopped = CADICAL_SHIM_ENUM_EXACT;
  cadical_shim_enum_stop_cb stop;
  void *state;

  Enumerator (int max_var, unsigned long long mm, unsigned long long ml,
              cadical_shim_enum_stop_cb cb, void *s)
      : value (max_var + 1, 0), max_models (mm), max_literals (ml), stop (cb),
        state (s) {}

  void notify_assignment (const std::vector<int> &lits) override {
    for (int lit : lits) {
      int &v = value[std::abs (lit)];
      // Root literals are notified again after local search.
      if (v == lit)
        continue;
      trail.push_back (lit);
      v = lit;
    }
  }
  void notify_new_decision_level () override {
    starts.push_back (trail.size ());
  }
  void notify_backtrack (size_t level) override {
    if (level >= starts.size ())
      return;
    const size_t keep = starts[level];
    for (size_t i = keep; i < trail.size (); i++)
      value[std::abs (trail[i])] = 0;
    trail.resize (keep);
    starts.resize (level);
  }
  bool cb_check_found_model (const std::vector<int> &model) override {
    // Accepting a model ends the solve: past a stop, at a cap, or on a copy
    // gone wrong.
    if (stopped != CADICAL_SHIM_ENUM_EXACT)
      return true;
    // The decisions read off the copy are the solver's only if the copy
    // agrees with the model.
    for (int lit : model)
      if (value[std::abs (lit)] != lit) {
        stopped = CADICAL_SHIM_ENUM_UNTRACKED;
        return true;
      }
    models++;
    pending.clear ();
    // A level whose decision is a variable outside the observed set starts
    // where the next one does; it adds nothing.
    size_t last = trail.size ();
    for (size_t s : starts)
      if (s < trail.size () && s != last)
        pending.push_back (-trail[last = s]);
    if (pending.empty ())
      return true;
    literals += pending.size ();
    if (models >= max_models) {
      stopped = CADICAL_SHIM_ENUM_MODEL_CAP;
      return true;
    }
    if (literals >= max_literals) {
      stopped = CADICAL_SHIM_ENUM_LITERAL_CAP;
      return true;
    }
    has_pending = true;
    pos = 0;
    return false;
  }
  bool cb_has_external_clause (bool &forgettable) override {
    forgettable = false;
    return has_pending;
  }
  int cb_add_external_clause_lit () override {
    if (pos < pending.size ())
      return pending[pos++];
    has_pending = false;
    return 0;
  }
  bool terminate () override {
    if (stopped != CADICAL_SHIM_ENUM_EXACT)
      return true;
    if (stop (state, models, literals))
      stopped = CADICAL_SHIM_ENUM_STOPPED;
    return stopped != CADICAL_SHIM_ENUM_EXACT;
  }
};

} // namespace

extern "C" {

cadical_shim_solver *cadical_shim_new (void) {
  return reinterpret_cast<cadical_shim_solver *> (new (std::nothrow) Wrapper ());
}

void cadical_shim_delete (cadical_shim_solver *s) { delete unwrap (s); }

void cadical_shim_add (cadical_shim_solver *s, int lit) {
  unwrap (s)->solver.add (lit);
}

void cadical_shim_assume (cadical_shim_solver *s, int lit) {
  unwrap (s)->solver.assume (lit);
}

void cadical_shim_constrain (cadical_shim_solver *s, int lit) {
  unwrap (s)->solver.constrain (lit);
}

int cadical_shim_solve (cadical_shim_solver *s) {
  return unwrap (s)->solver.solve ();
}

int cadical_shim_simplify (cadical_shim_solver *s, int rounds) {
  return unwrap (s)->solver.simplify (rounds);
}

int cadical_shim_val (cadical_shim_solver *s, int lit) {
  return unwrap (s)->solver.val (lit);
}

int cadical_shim_fixed (cadical_shim_solver *s, int lit) {
  return unwrap (s)->solver.fixed (lit);
}

bool cadical_shim_flippable (cadical_shim_solver *s, int lit) {
  return unwrap (s)->solver.flippable (lit);
}

bool cadical_shim_is_satisfied (cadical_shim_solver *s) {
  return unwrap (s)->solver.state () == CaDiCaL::SATISFIED;
}

bool cadical_shim_is_ready (cadical_shim_solver *s) {
  return (unwrap (s)->solver.state () & CaDiCaL::READY) != 0;
}

void cadical_shim_freeze (cadical_shim_solver *s, int lit) {
  unwrap (s)->solver.freeze (lit);
}

void cadical_shim_melt (cadical_shim_solver *s, int lit) {
  unwrap (s)->solver.melt (lit);
}

bool cadical_shim_frozen (cadical_shim_solver *s, int lit) {
  return unwrap (s)->solver.frozen (lit);
}

void cadical_shim_phase (cadical_shim_solver *s, int lit) {
  unwrap (s)->solver.phase (lit);
}

void cadical_shim_unphase (cadical_shim_solver *s, int lit) {
  unwrap (s)->solver.unphase (lit);
}

int cadical_shim_propagate (cadical_shim_solver *s) {
  CaDiCaL::Solver &solver = unwrap (s)->solver;
  const int res = solver.propagate ();
  // `solve` drops its assumptions whatever the answer; `propagate` keeps them
  // after an unknown one, and the next call would assume them again.
  if (!res)
    solver.reset_assumptions ();
  return res;
}

void cadical_shim_reserve (cadical_shim_solver *s, int min_max_var) {
  unwrap (s)->solver.reserve (min_max_var);
}

bool cadical_shim_limit (cadical_shim_solver *s, const char *name, int val) {
  return unwrap (s)->solver.limit (name, val);
}

bool cadical_shim_set_option (cadical_shim_solver *s, const char *name,
                              int val) {
  return unwrap (s)->solver.set (name, val);
}

bool cadical_shim_traverse_clauses (cadical_shim_solver *s,
                                    cadical_shim_clause_cb cb, void *state) {
  FnClauseIterator it (cb, state);
  return unwrap (s)->solver.traverse_clauses (it);
}

void cadical_shim_connect_terminator (cadical_shim_solver *s,
                                      cadical_shim_terminate_cb cb,
                                      void *state) {
  Wrapper *w = unwrap (s);
  // Replacing an existing terminator must not leak the old adapter.
  w->solver.disconnect_terminator ();
  delete w->terminator;
  w->terminator = new FnTerminator (cb, state);
  w->solver.connect_terminator (w->terminator);
}

void cadical_shim_disconnect_terminator (cadical_shim_solver *s) {
  Wrapper *w = unwrap (s);
  w->solver.disconnect_terminator ();
  delete w->terminator;
  w->terminator = nullptr;
}

int cadical_shim_enumerate (cadical_shim_solver *s, const int *vars, int nvars,
                            unsigned long long max_models,
                            unsigned long long max_literals,
                            cadical_shim_enum_stop_cb stop, void *state,
                            unsigned long long *models,
                            unsigned long long *literals) {
  Wrapper *w = unwrap (s);
  CaDiCaL::Solver &solver = w->solver;
  int max_var = solver.vars ();
  for (int i = 0; i < nvars; i++)
    max_var = std::max (max_var, vars[i]);
  Enumerator e (max_var, max_models, max_literals, stop, state);
  solver.connect_external_propagator (&e);
  for (int i = 0; i < nvars; i++)
    solver.add_observed_var (vars[i]);
  // The enumerator is the terminator for this solve; one the caller had
  // connected is put back afterwards.
  solver.disconnect_terminator ();
  solver.connect_terminator (&e);
  const int res = solver.solve ();
  solver.disconnect_terminator ();
  if (w->terminator)
    solver.connect_terminator (w->terminator);
  solver.disconnect_external_propagator ();
  *models = e.models;
  *literals = e.literals;
  if (e.stopped != CADICAL_SHIM_ENUM_EXACT)
    return e.stopped;
  // Unsatisfiable: every model was blocked. Satisfiable, with no stop: the
  // last model had no decision and was accepted. Unknown with no stop of the
  // enumerator's own comes from a limit the caller set.
  return res == 0 ? CADICAL_SHIM_ENUM_STOPPED : CADICAL_SHIM_ENUM_EXACT;
}

long long cadical_shim_redundant (cadical_shim_solver *s) {
  return unwrap (s)->solver.redundant ();
}

long long cadical_shim_irredundant (cadical_shim_solver *s) {
  return unwrap (s)->solver.irredundant ();
}

double cadical_shim_score_of (cadical_shim_solver *s, int lit) {
  return vitri_cadical_score_of (&unwrap (s)->solver, lit);
}

void cadical_shim_search_stats (cadical_shim_solver *s, long long *out,
                                unsigned long n) {
  vitri_cadical_search_stats (&unwrap (s)->solver, out, n);
}

} // extern "C"
