#ifndef TREE_SITTER_ERROR_COSTS_H_
#define TREE_SITTER_ERROR_COSTS_H_

#include <limits.h>

#define ERROR_STATE 0
#define ERROR_COST_PER_RECOVERY 500
#define ERROR_COST_PER_MISSING_TREE 110
#define ERROR_COST_PER_SKIPPED_TREE 100
#define ERROR_COST_PER_SKIPPED_LINE 30
#define ERROR_COST_PER_SKIPPED_CHAR 1

// UINT_MAX denotes the absence of any competing parse version.
#define TS_MAX_ERROR_COST (UINT_MAX - 1)

static inline unsigned ts_error_cost_add(unsigned a, unsigned b) {
  const unsigned max_cost = TS_MAX_ERROR_COST;
  return a >= max_cost || b > max_cost - a ? max_cost : a + b;
}

static inline unsigned ts_error_cost_multiply(unsigned a, unsigned b) {
  const unsigned max_cost = TS_MAX_ERROR_COST;
  return b && a > max_cost / b ? max_cost : a * b;
}

static inline int ts_dynamic_precedence_add(int a, int b) {
  if (b > 0 && a > INT_MAX - b) return INT_MAX;
  if (b < 0 && a < INT_MIN - b) return INT_MIN;
  return a + b;
}

#endif
