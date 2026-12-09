#include "tree_sitter/api.h"
#include "./parser.h"
#include <stddef.h>
#include <stdint.h>

#ifdef TREE_SITTER_FEATURE_WASM

#include "./alloc.h"
#include "./array.h"
#include "./atomic.h"
#include "./language.h"
#include "./lexer.h"
#include "./wasm-stdlib/external_scanner_stdlib.h"
#include "./wasm_store.h"

#include <string.h>
#include <wasm.h>
#include <wasmtime.h>

#ifdef _MSC_VER
#pragma warning(push)
#pragma warning(disable : 4100)
#elif defined(__GNUC__) || defined(__clang__)
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-parameter"
#endif

#define array_len(a) (sizeof(a) / sizeof(a[0]))

// The following symbols from the C and C++ standard libraries are available
// for external scanners to use.
const char *STDLIB_SYMBOLS[] = {
  #include "./wasm-stdlib/imports.txt"
};

// The contents of the `dylink.0` custom section of a Wasm module,
// as specified by the current WebAssembly dynamic linking ABI proposal.
typedef struct {
  uint32_t memory_size;
  uint32_t memory_align;
  uint32_t table_size;
  uint32_t table_align;
} WasmDylinkInfo;

// WasmLanguageId - A pointer used to identify a language. This language id is
// reference-counted, so that its ownership can be shared between the language
// itself and the instances of the language that are held in Wasm stores.
typedef struct {
  volatile uint32_t ref_count;
  volatile uint32_t is_language_deleted;
} WasmLanguageId;

// TSWasmLanguage - A reference-counted language loaded from a Wasm module.
// This data is read-only and does not reference a particular Wasm store, so it
// can be shared by all users of the language.
typedef struct {
  TSLanguage language;
  volatile uint32_t ref_count;
  WasmLanguageId *language_id;
  wasmtime_module_t *module;
  const char *name;
  char *symbol_name_buffer;
  char *field_name_buffer;
  WasmDylinkInfo dylink_info;
} TSWasmLanguage;

static inline TSWasmLanguage *ts_language__wasm_language(const TSLanguage *self) {
  return (TSWasmLanguage *)((char *)self - offsetof(TSWasmLanguage, language));
}

// LanguageWasmInstance - Additional data associated with an instantiation of
// a `TSLanguage` in a particular Wasm store. The Wasm store holds one of
// these structs for each language that it has instantiated.
typedef struct {
  WasmLanguageId *language_id;
  wasmtime_instance_t instance;
  int32_t external_states_address;
  wasmtime_func_t lex_main_fn;
  wasmtime_func_t lex_keyword_fn;
  wasmtime_func_t scanner_create_fn;
  wasmtime_func_t scanner_destroy_fn;
  wasmtime_func_t scanner_serialize_fn;
  wasmtime_func_t scanner_deserialize_fn;
  wasmtime_func_t scanner_scan_fn;
} LanguageWasmInstance;

typedef struct {
  wasmtime_func_t reset_heap;
  wasmtime_func_t proc_exit;
  wasmtime_func_t abort;
  wasmtime_func_t assert_fail;
  wasmtime_func_t notify_memory_growth;
  wasmtime_func_t debug_message;
  wasmtime_func_t at_exit;
  wasmtime_func_t args_get;
  wasmtime_func_t args_sizes_get;
} BuiltinFunctionIndices;

// TSWasmStore - A struct that allows a given `Parser` to use Wasm-backed
// languages. This struct is mutable, and can only be used by one parser at a
// time.
struct TSWasmStore {
  wasm_engine_t *engine;
  wasmtime_store_t *store;
  wasmtime_table_t function_table;
  wasmtime_memory_t memory;
  TSLexer *current_lexer;
  LanguageWasmInstance current_instance;
  const char *current_language_name;
  Array(LanguageWasmInstance) language_instances;
  uint32_t current_memory_offset;
  uint32_t current_function_table_offset;
  wasmtime_func_t *stdlib_fn_indices;
  BuiltinFunctionIndices builtin_fn_indices;
  wasmtime_global_t stack_pointer_global;
  wasm_globaltype_t *const_i32_type;
  bool has_error;
  char error_message[512];
  uint32_t lexer_address;
};

typedef Array(char) StringData;

// LanguageInWasmMemory - The memory layout of a `TSLanguage` when compiled to
// wasm32. This is used to copy static language data out of the Wasm memory.
typedef struct {
  uint32_t abi_version;
  uint32_t symbol_count;
  uint32_t alias_count;
  uint32_t token_count;
  uint32_t external_token_count;
  uint32_t state_count;
  uint32_t large_state_count;
  uint32_t production_id_count;
  uint32_t field_count;
  uint16_t max_alias_sequence_length;
  int32_t parse_table;
  int32_t small_parse_table;
  int32_t small_parse_table_map;
  int32_t parse_actions;
  int32_t symbol_names;
  int32_t field_names;
  int32_t field_map_slices;
  int32_t field_map_entries;
  int32_t symbol_metadata;
  int32_t public_symbol_map;
  int32_t alias_map;
  int32_t alias_sequences;
  int32_t lex_modes;
  int32_t lex_fn;
  int32_t keyword_lex_fn;
  TSSymbol keyword_capture_token;
  struct {
    int32_t states;
    int32_t symbol_map;
    int32_t create;
    int32_t destroy;
    int32_t scan;
    int32_t serialize;
    int32_t deserialize;
  } external_scanner;
  int32_t primary_state_ids;
  int32_t name;
  int32_t reserved_words;
  uint16_t max_reserved_word_set_size;
  uint32_t supertype_count;
  int32_t supertype_symbols;
  int32_t supertype_map_slices;
  int32_t supertype_map_entries;
  TSLanguageMetadata metadata;
} LanguageInWasmMemory;

// LexerInWasmMemory - The memory layout of a `TSLexer` when compiled to wasm32.
// This is used to copy mutable lexing state in and out of the Wasm memory.
typedef struct {
  int32_t lookahead;
  TSSymbol result_symbol;
  int32_t advance;
  int32_t mark_end;
  int32_t get_column;
  int32_t is_at_included_range_start;
  int32_t eof;
} LexerInWasmMemory;

// Linear memory layout:
// [ <-- stack | stdlib statics | lexer | language statics --> | serialization_buffer | heap --> ]
#define MAX_MEMORY_SIZE (128 * 1024 * 1024 / MEMORY_PAGE_SIZE)

/************************
 * WasmDylinkMemoryInfo
 ***********************/

typedef struct {
  const uint8_t *data;
  size_t offset;
  size_t size;
} WasmReader;

static bool wasm_reader__read_u8(WasmReader *reader, uint8_t *result) {
  if (reader->offset >= reader->size) return false;
  *result = reader->data[reader->offset++];
  return true;
}

static bool wasm_reader__read_uleb128(WasmReader *reader, uint32_t *result) {
  uint32_t value = 0;
  for (unsigned shift = 0; shift < 32; shift += 7) {
    uint8_t byte;
    if (!wasm_reader__read_u8(reader, &byte)) return false;
    if (shift == 28 && (byte & 0xf0) != 0) return false;
    value |= (uint32_t)(byte & 0x7f) << shift;
    if ((byte & 0x80) == 0) {
      *result = value;
      return true;
    }
  }
  return false;
}

static bool wasm_dylink_info__parse(
  const uint8_t *bytes,
  size_t length,
  WasmDylinkInfo *info
) {
  const uint8_t WASM_MAGIC_NUMBER[4] = {0, 'a', 's', 'm'};
  const uint8_t WASM_VERSION[4] = {1, 0, 0, 0};
  const uint8_t WASM_CUSTOM_SECTION = 0x0;
  const uint8_t WASM_DYLINK_MEM_INFO = 0x1;

  if (length < 8) return false;
  if (memcmp(bytes, WASM_MAGIC_NUMBER, 4) != 0) return false;
  if (memcmp(bytes + 4, WASM_VERSION, 4) != 0) return false;

  WasmReader reader = {
    .data = bytes,
    .offset = 8,
    .size = length,
  };

  while (reader.offset < reader.size) {
    uint8_t section_id;
    uint32_t section_length;
    if (
      !wasm_reader__read_u8(&reader, &section_id) ||
      !wasm_reader__read_uleb128(&reader, &section_length) ||
      section_length > reader.size - reader.offset
    ) return false;
    size_t section_end = reader.offset + section_length;

    if (section_id == WASM_CUSTOM_SECTION) {
      size_t previous_size = reader.size;
      reader.size = section_end;
      uint32_t name_length;
      if (
        !wasm_reader__read_uleb128(&reader, &name_length) ||
        name_length > reader.size - reader.offset
      ) return false;
      size_t name_end = reader.offset + name_length;

      if (name_length == 8 && memcmp(&reader.data[reader.offset], "dylink.0", 8) == 0) {
        reader.offset = name_end;
        while (reader.offset < section_end) {
          uint8_t subsection_type;
          uint32_t subsection_size;
          if (
            !wasm_reader__read_u8(&reader, &subsection_type) ||
            !wasm_reader__read_uleb128(&reader, &subsection_size) ||
            subsection_size > section_end - reader.offset
          ) return false;
          size_t subsection_end = reader.offset + subsection_size;
          if (subsection_type == WASM_DYLINK_MEM_INFO) {
            reader.size = subsection_end;
            if (
              !wasm_reader__read_uleb128(&reader, &info->memory_size) ||
              !wasm_reader__read_uleb128(&reader, &info->memory_align) ||
              !wasm_reader__read_uleb128(&reader, &info->table_size) ||
              !wasm_reader__read_uleb128(&reader, &info->table_align) ||
              reader.offset != subsection_end
            ) return false;
            return true;
          }
          reader.offset = subsection_end;
        }
      }
      reader.size = previous_size;
    }
    reader.offset = section_end;
  }
  return false;
}

/*******************************************
 * Native callbacks exposed to Wasm modules
 *******************************************/

static wasm_trap_t *callback__abort(
  void *env,
  wasmtime_caller_t* caller,
  wasmtime_val_raw_t *args_and_results,
  size_t args_and_results_len
) {
  return wasmtime_trap_new("Wasm module called abort", 24);
}

static wasm_trap_t *callback__debug_message(
  void *env,
  wasmtime_caller_t* caller,
  wasmtime_val_raw_t *args_and_results,
  size_t args_and_results_len
) {
  wasmtime_context_t *context = wasmtime_caller_context(caller);
  TSWasmStore *store = env;
  ts_assert(args_and_results_len == 2);
  uint32_t string_address = args_and_results[0].i32;
  uint32_t value = args_and_results[1].i32;
  const uint8_t *memory = wasmtime_memory_data(context, &store->memory);
  size_t memory_size = wasmtime_memory_data_size(context, &store->memory);
  const uint8_t *start = string_address < memory_size ? &memory[string_address] : NULL;
  const uint8_t *end = start ? memchr(start, 0, memory_size - string_address) : NULL;
  if (!end) {
    const char *error = "invalid Wasm debug string";
    return wasmtime_trap_new(error, strlen(error));
  }
  if (store->current_lexer) {
    TSLogger logger = ((Lexer *)store->current_lexer)->logger;
    if (logger.log) {
      char message[256];
      size_t length = end - start;
      snprintf(message, sizeof(message), "Wasm: %.*s %u",
               (int)(length < 200 ? length : 200), (const char *)start, value);
      logger.log(logger.payload, TSLogTypeLex, message);
    }
  }
  return NULL;
}

static wasm_trap_t *callback__noop(
  void *env,
  wasmtime_caller_t* caller,
  wasmtime_val_raw_t *args_and_results,
  size_t args_and_results_len
) {
  return NULL;
}

static wasm_trap_t *callback__return_success(
  void *env, wasmtime_caller_t *caller, wasmtime_val_raw_t *args_and_results, size_t args_and_results_len
) {
  args_and_results[0].i32 = 0;
  return NULL;
}

static wasm_trap_t *callback__args_sizes_get(
  void *env, wasmtime_caller_t *caller, wasmtime_val_raw_t *args_and_results, size_t args_and_results_len
) {
  TSWasmStore *store = env;
  wasmtime_context_t *context = wasmtime_caller_context(caller);
  size_t memory_size = wasmtime_memory_data_size(context, &store->memory);
  uint32_t count = args_and_results[0].i32;
  uint32_t size = args_and_results[1].i32;
  if (count > memory_size || sizeof(uint32_t) > memory_size - count ||
      size > memory_size || sizeof(uint32_t) > memory_size - size) {
    const char *error = "Wasm args_sizes_get output out of bounds";
    return wasmtime_trap_new(error, strlen(error));
  }
  uint8_t *memory = wasmtime_memory_data(context, &store->memory);
  memset(&memory[count], 0, sizeof(uint32_t));
  memset(&memory[size], 0, sizeof(uint32_t));
  args_and_results[0].i32 = 0;
  return NULL;
}

static wasm_trap_t *callback__lexer_advance(
  void *env,
  wasmtime_caller_t* caller,
  wasmtime_val_raw_t *args_and_results,
  size_t args_and_results_len
) {
  wasmtime_context_t *context = wasmtime_caller_context(caller);
  ts_assert(args_and_results_len == 2);

  TSWasmStore *store = env;
  TSLexer *lexer = store->current_lexer;
  bool skip = args_and_results[1].i32;
  lexer->advance(lexer, skip);

  uint8_t *memory = wasmtime_memory_data(context, &store->memory);
  memcpy(&memory[store->lexer_address], &lexer->lookahead, sizeof(lexer->lookahead));
  return NULL;
}

static wasm_trap_t *callback__lexer_mark_end(
  void *env,
  wasmtime_caller_t* caller,
  wasmtime_val_raw_t *args_and_results,
  size_t args_and_results_len
) {
  TSWasmStore *store = env;
  TSLexer *lexer = store->current_lexer;
  lexer->mark_end(lexer);
  return NULL;
}

static wasm_trap_t *callback__lexer_get_column(
  void *env,
  wasmtime_caller_t* caller,
  wasmtime_val_raw_t *args_and_results,
  size_t args_and_results_len
) {
  TSWasmStore *store = env;
  TSLexer *lexer = store->current_lexer;
  uint32_t result = lexer->get_column(lexer);
  args_and_results[0].i32 = result;
  return NULL;
}

static wasm_trap_t *callback__lexer_is_at_included_range_start(
  void *env,
  wasmtime_caller_t* caller,
  wasmtime_val_raw_t *args_and_results,
  size_t args_and_results_len
) {
  TSWasmStore *store = env;
  TSLexer *lexer = store->current_lexer;
  bool result = lexer->is_at_included_range_start(lexer);
  args_and_results[0].i32 = result;
  return NULL;
}

static wasm_trap_t *callback__lexer_eof(
  void *env,
  wasmtime_caller_t* caller,
  wasmtime_val_raw_t *args_and_results,
  size_t args_and_results_len
) {
  TSWasmStore *store = env;
  TSLexer *lexer = store->current_lexer;
  bool result = lexer->eof(lexer);
  args_and_results[0].i32 = result;
  return NULL;
}

typedef struct {
  void *storage_location;
  wasmtime_func_unchecked_callback_t callback;
  wasm_functype_t *type;
} FunctionDefinition;

typedef struct {
  const uint8_t *data;
  size_t size;
  size_t start;
} WasmMemory;

static bool wasm_memory__contains(const WasmMemory *memory, int32_t address, size_t size) {
  if (address < 0) return false;
  size_t start = (size_t)address;
  return start >= memory->start && start <= memory->size && size <= memory->size - start;
}

static bool wasm_memory__read(const WasmMemory *memory, int32_t address, void *result, size_t size) {
  if (!wasm_memory__contains(memory, address, size)) return false;
  memcpy(result, &memory->data[address], size);
  return true;
}

static bool wasm_memory__read_language(
  const WasmMemory *memory, int32_t address, uint32_t abi_version, LanguageInWasmMemory *result
) {
  size_t size = sizeof(*result);
  if (abi_version < LANGUAGE_VERSION_WITH_PRIMARY_STATES) {
    size = offsetof(LanguageInWasmMemory, primary_state_ids);
  } else if (abi_version < LANGUAGE_VERSION_WITH_RESERVED_WORDS) {
    size = offsetof(LanguageInWasmMemory, name);
  }
  memset(result, 0, sizeof(*result));
  return wasm_memory__read(memory, address, result, size) && result->abi_version == abi_version;
}

static bool wasm_memory__string_length(const WasmMemory *memory, int32_t address, size_t *length) {
  if (!wasm_memory__contains(memory, address, 1)) return false;
  const uint8_t *data = &memory->data[address];
  size_t limit = memory->size - (size_t)address;
  for (size_t i = 0; i < limit; i++) {
    if (data[i] == 0) {
      *length = i;
      return true;
    }
  }
  return false;
}

static void *copy(const WasmMemory *memory, int32_t address, size_t size, bool *ok) {
  if (!*ok || size == 0) return NULL;
  if (!wasm_memory__contains(memory, address, size)) {
    *ok = false;
    return NULL;
  }
  void *result = ts_malloc(size);
  memcpy(result, &memory->data[address], size);
  return result;
}

static void *copy_unsized_static_array(
  const WasmMemory *memory,
  int32_t start_address,
  const int32_t all_addresses[],
  size_t address_count,
  size_t *size_out,
  bool *ok
) {
  if (!*ok) return NULL;
  if (start_address <= 0) {
    *ok = false;
    return NULL;
  }

  int32_t end_address = 0;
  for (unsigned i = 0; i < address_count; i++) {
    if (all_addresses[i] > start_address) {
      if (!end_address || all_addresses[i] < end_address) {
        end_address = all_addresses[i];
      }
    }
  }

  if (!end_address) {
    *ok = false;
    return NULL;
  }
  size_t size = end_address - start_address;
  if (!wasm_memory__contains(memory, start_address, size)) {
    *ok = false;
    return NULL;
  }
  void *result = ts_malloc(size);
  memcpy(result, &memory->data[start_address], size);
  *size_out = size;
  return result;
}

static void *copy_strings(
  const WasmMemory *memory,
  int32_t array_address,
  size_t count,
  StringData *string_data,
  bool *ok
) {
  if (!*ok) return NULL;
  if (count > SIZE_MAX / sizeof(char *)) {
    *ok = false;
    return NULL;
  }
  if (count > (SIZE_MAX / sizeof(int32_t)) ||
      !wasm_memory__contains(memory, array_address, count * sizeof(int32_t))) {
    *ok = false;
    return NULL;
  }

  const char **result = ts_malloc(count * sizeof(char *));
  for (unsigned i = 0; i < count; i++) {
    int32_t address;
    memcpy(&address, &memory->data[array_address + i * sizeof(address)], sizeof(address));
    if (address == 0) {
      result[i] = (const char *)-1;
    } else {
      size_t len;
      if (!wasm_memory__string_length(memory, address, &len) || len > UINT32_MAX) {
        ts_free(result);
        *ok = false;
        return NULL;
      }
      result[i] = (const char *)(uintptr_t)string_data->size;
      array_extend(string_data, len + 1, &memory->data[address]);
    }
  }
  for (unsigned i = 0; i < count; i++) {
    if (result[i] == (const char *)-1) {
      result[i] = NULL;
    } else {
      result[i] = string_data->contents + (uintptr_t)result[i];
    }
  }
  return result;
}

static void *copy_string(
  const WasmMemory *memory,
  int32_t address,
  bool *ok
) {
  if (!*ok) return NULL;
  size_t len;
  if (!wasm_memory__string_length(memory, address, &len)) {
    *ok = false;
    return NULL;
  }
  const char *string = (const char *)&memory->data[address];
  char *result = ts_malloc(len + 1);
  memcpy(result, string, len + 1);
  return result;
}

static bool wasm_language__valid_table_value(
  const TSLanguage *language, TSSymbol symbol, uint16_t value, size_t action_count, uint8_t *validated
) {
  if (symbol >= language->symbol_count) return false;
  if (symbol >= language->token_count) return value < language->state_count;
  if (value >= action_count) return false;
  unsigned byte = value / 8;
  uint8_t mask = (uint8_t)(1u << (value % 8));
  if (validated[byte] & mask) return true;

  const TSParseActionEntry *entry = &language->parse_actions[value];
  if (entry->entry.count >= action_count - value) return false;
  for (unsigned i = 1; i <= entry->entry.count; i++) {
    const TSParseAction *action = &entry[i].action;
    switch (action->type) {
      case TSParseActionTypeShift:
        if (!action->shift.extra && action->shift.state >= language->state_count) return false;
        break;
      case TSParseActionTypeReduce:
        if (action->reduce.symbol >= language->symbol_count ||
            (action->reduce.production_id && action->reduce.production_id >= language->production_id_count)) {
          return false;
        }
        break;
      case TSParseActionTypeAccept:
      case TSParseActionTypeRecover:
        break;
      default:
        return false;
    }
  }
  validated[byte] |= mask;
  return true;
}

static bool wasm_language__valid_parse_tables(
  const TSLanguage *language, size_t action_bytes, size_t small_table_bytes
) {
  size_t action_count = action_bytes / sizeof(TSParseActionEntry);
  if (!action_count) return false;
  uint8_t validated[UINT16_MAX / 8 + 1] = {0};
  for (uint32_t state = 0; state < language->large_state_count; state++) {
    const uint16_t *row = &language->parse_table[(size_t)state * language->symbol_count];
    for (uint32_t symbol = 0; symbol < language->symbol_count; symbol++) {
      if (!wasm_language__valid_table_value(language, symbol, row[symbol], action_count, validated)) return false;
    }
  }
  size_t small_count = small_table_bytes / sizeof(uint16_t);
  for (uint32_t state = language->large_state_count; state < language->state_count; state++) {
    size_t i = language->small_parse_table_map[state - language->large_state_count];
    if (i >= small_count) return false;
    uint16_t group_count = language->small_parse_table[i++];
    for (uint16_t group = 0; group < group_count; group++) {
      if (small_count - i < 2) return false;
      uint16_t value = language->small_parse_table[i++];
      uint16_t symbol_count = language->small_parse_table[i++];
      if (!symbol_count || symbol_count > small_count - i) return false;
      for (uint16_t j = 0; j < symbol_count; j++) {
        if (!wasm_language__valid_table_value(language, language->small_parse_table[i++], value, action_count, validated)) {
          return false;
        }
      }
    }
  }
  return true;
}

static bool wasm_language__valid_external_states(
  const WasmMemory *memory, const TSLanguage *language, int32_t address
) {
  uint16_t max_state = 0;
  for (uint32_t i = 0; i < language->state_count; i++) {
    TSLexerMode mode = ts_language_lex_mode_for_state(language, i);
    if (mode.external_lex_state > max_state) max_state = mode.external_lex_state;
  }
  if (!language->external_token_count) return !max_state;
  uint64_t size = ((uint64_t)max_state + 1) * language->external_token_count;
  return size <= SIZE_MAX && wasm_memory__contains(memory, address, (size_t)size);
}

static void delete_partially_loaded_language(
  TSWasmLanguage *result,
  StringData *symbol_name_buffer,
  StringData *field_name_buffer
) {
  if (result) {
    TSLanguage *language = &result->language;
    ts_free((void *)language->alias_map);
    ts_free((void *)language->alias_sequences);
    ts_free((void *)language->external_scanner.symbol_map);
    ts_free((void *)language->field_map_entries);
    ts_free((void *)language->field_map_slices);
    ts_free((void *)language->field_names);
    ts_free((void *)language->lex_modes);
    ts_free((void *)language->name);
    ts_free((void *)language->parse_actions);
    ts_free((void *)language->parse_table);
    ts_free((void *)language->primary_state_ids);
    ts_free((void *)language->public_symbol_map);
    ts_free((void *)language->reserved_words);
    ts_free((void *)language->small_parse_table);
    ts_free((void *)language->small_parse_table_map);
    ts_free((void *)language->supertype_map_entries);
    ts_free((void *)language->supertype_map_slices);
    ts_free((void *)language->supertype_symbols);
    ts_free((void *)language->symbol_metadata);
    ts_free((void *)language->symbol_names);
    ts_free(result);
  }
  array_delete(symbol_name_buffer);
  array_delete(field_name_buffer);
}

static bool name_eq(const wasm_name_t *name, const char *string) {
  size_t length = strlen(string);
  return name->size == length && memcmp(name->data, string, length) == 0;
}

static inline wasm_functype_t* wasm_functype_new_4_0(
  wasm_valtype_t* p1,
  wasm_valtype_t* p2,
  wasm_valtype_t* p3,
  wasm_valtype_t* p4
) {
  wasm_valtype_t* ps[4] = {p1, p2, p3, p4};
  wasm_valtype_vec_t params, results;
  wasm_valtype_vec_new(&params, 4, ps);
  wasm_valtype_vec_new_empty(&results);
  return wasm_functype_new(&params, &results);
}

#define format(output, ...) \
  do { \
    size_t message_length = snprintf((char *)NULL, 0, __VA_ARGS__); \
    *output = ts_malloc(message_length + 1); \
    snprintf(*output, message_length + 1, __VA_ARGS__); \
  } while (0)

WasmLanguageId *language_id_new(void) {
  WasmLanguageId *self = ts_malloc(sizeof(WasmLanguageId));
  self->is_language_deleted = false;
  self->ref_count = 1;
  return self;
}

WasmLanguageId *language_id_clone(WasmLanguageId *self) {
  atomic_inc(&self->ref_count);
  return self;
}

void language_id_delete(WasmLanguageId *self) {
  if (atomic_dec(&self->ref_count) == 0) {
    ts_free(self);
  }
}

static wasmtime_extern_t get_builtin_extern(
  wasmtime_func_t *func
) {
  return (wasmtime_extern_t) {
    .kind = WASMTIME_EXTERN_FUNC,
    .of.func = *func
  };
}

static bool ts_wasm_store__provide_builtin_import(
  TSWasmStore *self,
  const wasm_name_t *import_name,
  wasmtime_extern_t *import,
  wasmtime_error_t **error
) {
  wasmtime_context_t *context = wasmtime_store_context(self->store);

  // Dynamic linking parameters
  if (name_eq(import_name, "__memory_base")) {
    wasmtime_val_t value = WASM_I32_VAL(self->current_memory_offset);
    wasmtime_global_t global;
    *error = wasmtime_global_new(context, self->const_i32_type, &value, &global);
    if (*error) return false;
    *import = (wasmtime_extern_t) {.kind = WASMTIME_EXTERN_GLOBAL, .of.global = global};
  } else if (name_eq(import_name, "__table_base")) {
    wasmtime_val_t value = WASM_I32_VAL(self->current_function_table_offset);
    wasmtime_global_t global;
    *error = wasmtime_global_new(context, self->const_i32_type, &value, &global);
    if (*error) return false;
    *import = (wasmtime_extern_t) {.kind = WASMTIME_EXTERN_GLOBAL, .of.global = global};
  } else if (name_eq(import_name, "__stack_pointer")) {
    *import = (wasmtime_extern_t) {.kind = WASMTIME_EXTERN_GLOBAL, .of.global = self->stack_pointer_global};
  } else if (name_eq(import_name, "__indirect_function_table")) {
    *import = (wasmtime_extern_t) {.kind = WASMTIME_EXTERN_TABLE, .of.table = self->function_table};
  } else if (name_eq(import_name, "memory")) {
    *import = (wasmtime_extern_t) {.kind = WASMTIME_EXTERN_MEMORY, .of.memory = self->memory};
  }

  // Builtin functions
  else if (name_eq(import_name, "__assert_fail")) {
    *import = get_builtin_extern(&self->builtin_fn_indices.assert_fail);
  } else if (name_eq(import_name, "__cxa_atexit")) {
    *import = get_builtin_extern(&self->builtin_fn_indices.at_exit);
  } else if (name_eq(import_name, "args_get")) {
    *import = get_builtin_extern(&self->builtin_fn_indices.args_get);
  } else if (name_eq(import_name, "args_sizes_get")) {
    *import = get_builtin_extern(&self->builtin_fn_indices.args_sizes_get);
  } else if (name_eq(import_name, "abort")) {
    *import = get_builtin_extern(&self->builtin_fn_indices.abort);
  } else if (name_eq(import_name, "proc_exit")) {
    *import = get_builtin_extern(&self->builtin_fn_indices.proc_exit);
  } else if (name_eq(import_name, "emscripten_notify_memory_growth")) {
    *import = get_builtin_extern(&self->builtin_fn_indices.notify_memory_growth);
  } else if (name_eq(import_name, "tree_sitter_debug_message")) {
    *import = get_builtin_extern(&self->builtin_fn_indices.debug_message);
  } else {
    return false;
  }

  return true;
}

static bool ts_wasm_store__is_module_initializer(const wasm_name_t *name) {
  return name_eq(name, "_initialize") ||
         name_eq(name, "__wasm_apply_data_relocs") ||
         name_eq(name, "__wasm_call_ctors");
}

static bool ts_wasm_store__call_module_initializer(
  wasmtime_context_t *context, const wasmtime_extern_t *export,
  wasmtime_error_t **error, wasm_trap_t **trap
) {
  if (export->kind != WASMTIME_EXTERN_FUNC) return false;
  *error = wasmtime_func_call(context, &export->of.func, NULL, 0, NULL, 0, trap);
  return !*error && !*trap;
}

static void wasm_format_failure(
  char **result, const char *operation, wasmtime_error_t *error, wasm_trap_t *trap
) {
  wasm_message_t message = WASM_EMPTY_VEC;
  if (error) wasmtime_error_message(error, &message);
  else if (trap) wasm_trap_message(trap, &message);
  if (message.size) {
    format(result, "%s: %.*s", operation, (int)message.size, message.data);
  } else {
    format(result, "%s: %s", operation, !error && !trap ? "unexpected export kind" : "no Wasmtime diagnostic");
  }
  wasm_byte_vec_delete(&message);
}

TSWasmStore *ts_wasm_store_new(TSWasmEngine *engine, TSWasmError *wasm_error) {
  TSWasmStore *self = ts_calloc(1, sizeof(TSWasmStore));
  wasmtime_store_t *store = wasmtime_store_new(engine, self, NULL);
  if (!store) {
    wasm_error->kind = TSWasmErrorKindAllocate;
    format(&wasm_error->message, "failed to allocate Wasmtime store");
    ts_free(self);
    return NULL;
  }
  wasmtime_context_t *context = wasmtime_store_context(store);
  wasmtime_error_t *error = NULL;
  wasm_trap_t *trap = NULL;
  wasm_message_t message = WASM_EMPTY_VEC;
  wasm_exporttype_vec_t export_types = WASM_EMPTY_VEC;
  wasm_importtype_vec_t import_types = WASM_EMPTY_VEC;
  wasmtime_extern_t *imports = NULL;
  wasmtime_module_t *stdlib_module = NULL;
  wasm_memorytype_t *memory_type = NULL;
  wasm_tabletype_t *table_type = NULL;
  wasmtime_func_t *lexer_funcs = NULL;

  // Define functions called by scanners via function pointers on the lexer.
  LexerInWasmMemory lexer = {
    .lookahead = 0,
    .result_symbol = 0,
  };
  FunctionDefinition lexer_definitions[] = {
    {
      &lexer.advance,
      callback__lexer_advance,
      wasm_functype_new_2_0(wasm_valtype_new_i32(), wasm_valtype_new_i32())
    },
    {
      &lexer.mark_end,
      callback__lexer_mark_end,
      wasm_functype_new_1_0(wasm_valtype_new_i32())
    },
    {
      &lexer.get_column,
      callback__lexer_get_column,
      wasm_functype_new_1_1(wasm_valtype_new_i32(), wasm_valtype_new_i32())
    },
    {
      &lexer.is_at_included_range_start,
      callback__lexer_is_at_included_range_start,
      wasm_functype_new_1_1(wasm_valtype_new_i32(), wasm_valtype_new_i32())
    },
    {
      &lexer.eof,
      callback__lexer_eof,
      wasm_functype_new_1_1(wasm_valtype_new_i32(), wasm_valtype_new_i32())
    },
  };

  // Define builtin functions that can be imported by scanners.
  BuiltinFunctionIndices builtin_fn_indices = {0};
  FunctionDefinition builtin_definitions[] = {
    {
      &builtin_fn_indices.proc_exit,
      callback__abort,
      wasm_functype_new_1_0(wasm_valtype_new_i32())
    },
    {
      &builtin_fn_indices.abort,
      callback__abort,
      wasm_functype_new_0_0()
    },
    {
      &builtin_fn_indices.assert_fail,
      callback__abort,
      wasm_functype_new_4_0(wasm_valtype_new_i32(), wasm_valtype_new_i32(), wasm_valtype_new_i32(), wasm_valtype_new_i32())
    },
    {
      &builtin_fn_indices.notify_memory_growth,
      callback__noop,
      wasm_functype_new_1_0(wasm_valtype_new_i32())
    },
    {
      &builtin_fn_indices.debug_message,
      callback__debug_message,
      wasm_functype_new_2_0(wasm_valtype_new_i32(), wasm_valtype_new_i32())
    },
    {
      &builtin_fn_indices.at_exit,
      callback__return_success,
      wasm_functype_new_3_1(wasm_valtype_new_i32(), wasm_valtype_new_i32(), wasm_valtype_new_i32(), wasm_valtype_new_i32())
    },
    {
      &builtin_fn_indices.args_get,
      callback__return_success,
      wasm_functype_new_2_1(wasm_valtype_new_i32(), wasm_valtype_new_i32(), wasm_valtype_new_i32())
    },
    {
      &builtin_fn_indices.args_sizes_get,
      callback__args_sizes_get,
      wasm_functype_new_2_1(wasm_valtype_new_i32(), wasm_valtype_new_i32(), wasm_valtype_new_i32())
    },
  };

  // Create all of the Wasm functions.
  unsigned builtin_definitions_len = array_len(builtin_definitions);
  unsigned lexer_definitions_len = array_len(lexer_definitions);
  lexer_funcs = ts_calloc(lexer_definitions_len, sizeof(wasmtime_func_t));
  for (unsigned i = 0; i < builtin_definitions_len; i++) {
    FunctionDefinition *definition = &builtin_definitions[i];
    wasmtime_func_t *func = (wasmtime_func_t *)definition->storage_location;
    wasmtime_func_new_unchecked(context, definition->type, definition->callback, self, NULL, func);
    wasm_functype_delete(definition->type);
  }
  for (unsigned i = 0; i < lexer_definitions_len; i++) {
    FunctionDefinition *definition = &lexer_definitions[i];
    wasmtime_func_new_unchecked(context, definition->type, definition->callback, self, NULL, &lexer_funcs[i]);
    wasm_functype_delete(definition->type);
  }

  // Compile the stdlib module.
  error = wasmtime_module_new(engine, STDLIB_WASM, STDLIB_WASM_LEN, &stdlib_module);
  if (error) {
    wasmtime_error_message(error, &message);
    wasm_error->kind = TSWasmErrorKindCompile;
    format(
      &wasm_error->message,
      "failed to compile Wasm stdlib: %.*s",
      (int)message.size, message.data
    );
    goto error;
  }

  // Retrieve the stdlib module's imports.
  wasmtime_module_imports(stdlib_module, &import_types);

  // Find the initial number of memory pages needed by the stdlib.
  const wasm_memorytype_t *stdlib_memory_type = NULL;
  for (unsigned i = 0; i < import_types.size; i++) {
    wasm_importtype_t *import_type = import_types.data[i];
    const wasm_name_t *import_name = wasm_importtype_name(import_type);
    if (name_eq(import_name, "memory")) {
      const wasm_externtype_t *type = wasm_importtype_type(import_type);
      stdlib_memory_type = wasm_externtype_as_memorytype_const(type);
    }
  }
  if (!stdlib_memory_type) {
    wasm_error->kind = TSWasmErrorKindCompile;
    format(
      &wasm_error->message,
      "Wasm stdlib is missing the 'memory' import"
    );
    goto error;
  }

  // Initialize store's memory
  uint64_t initial_memory_pages = wasmtime_memorytype_minimum(stdlib_memory_type);
  wasm_limits_t memory_limits = {.min = initial_memory_pages, .max = MAX_MEMORY_SIZE};
  memory_type = wasm_memorytype_new(&memory_limits);
  wasmtime_memory_t memory;
  error = wasmtime_memory_new(context, memory_type, &memory);
  if (error) {
    wasmtime_error_message(error, &message);
    wasm_error->kind = TSWasmErrorKindAllocate;
    format(
      &wasm_error->message,
      "failed to allocate Wasm memory: %.*s",
      (int)message.size, message.data
    );
    goto error;
  }
  wasm_memorytype_delete(memory_type);
  memory_type = NULL;

  // Initialize store's function table
  wasm_limits_t table_limits = {.min = 1, .max = wasm_limits_max_default};
  table_type = wasm_tabletype_new(wasm_valtype_new(WASM_FUNCREF), &table_limits);
  wasmtime_val_t initializer = {.kind = WASMTIME_FUNCREF};
  wasmtime_table_t function_table;
  error = wasmtime_table_new(context, table_type, &initializer, &function_table);
  if (error) {
    wasmtime_error_message(error, &message);
    wasm_error->kind = TSWasmErrorKindAllocate;
    format(
      &wasm_error->message,
      "failed to allocate Wasm table: %.*s",
      (int)message.size, message.data
    );
    goto error;
  }
  wasm_tabletype_delete(table_type);
  table_type = NULL;

  unsigned stdlib_symbols_len = array_len(STDLIB_SYMBOLS);

  // Define globals for the stack and heap start addresses.
  self->const_i32_type = wasm_globaltype_new(wasm_valtype_new_i32(), WASM_CONST);
  wasm_globaltype_t *var_i32_type = wasm_globaltype_new(wasm_valtype_new_i32(), WASM_VAR);

  wasmtime_val_t stack_pointer_value = WASM_I32_VAL(0);
  wasmtime_global_t stack_pointer_global;
  error = wasmtime_global_new(context, var_i32_type, &stack_pointer_value, &stack_pointer_global);
  wasm_globaltype_delete(var_i32_type);
  if (error) {
    wasm_error->kind = TSWasmErrorKindAllocate;
    wasm_format_failure(&wasm_error->message, "failed to allocate Wasm stack pointer", error, NULL);
    goto error;
  }

  *self = (TSWasmStore) {
    .engine = wasmtime_engine_clone(engine),
    .store = store,
    .memory = memory,
    .function_table = function_table,
    .language_instances = array_new(),
    .stdlib_fn_indices = ts_calloc(stdlib_symbols_len, sizeof(wasmtime_func_t)),
    .builtin_fn_indices = builtin_fn_indices,
    .stack_pointer_global = stack_pointer_global,
    .current_memory_offset = 0,
    .current_function_table_offset = 0,
    .const_i32_type = self->const_i32_type,
  };

  // Set up the imports for the stdlib module.
  imports = ts_calloc(import_types.size, sizeof(wasmtime_extern_t));
  for (unsigned i = 0; i < import_types.size; i++) {
    wasm_importtype_t *type = import_types.data[i];
    const wasm_name_t *import_name = wasm_importtype_name(type);
    if (!ts_wasm_store__provide_builtin_import(self, import_name, &imports[i], &error)) {
      wasm_error->kind = TSWasmErrorKindInstantiate;
      if (error) {
        wasm_format_failure(&wasm_error->message, "failed to allocate Wasm stdlib import", error, NULL);
        goto error;
      }
      format(
        &wasm_error->message,
        "unexpected import in Wasm stdlib: %.*s\n",
        (int)import_name->size, import_name->data
      );
      goto error;
    }
  }

  // Instantiate the stdlib module.
  wasmtime_instance_t instance;
  error = wasmtime_instance_new(context, stdlib_module, imports, import_types.size, &instance, &trap);
  ts_free(imports);
  imports = NULL;
  if (error) {
    wasmtime_error_message(error, &message);
    wasm_error->kind = TSWasmErrorKindInstantiate;
    format(
      &wasm_error->message,
      "failed to instantiate Wasm stdlib module: %.*s",
      (int)message.size, message.data
    );
    goto error;
  }
  if (trap) {
    wasm_trap_message(trap, &message);
    wasm_error->kind = TSWasmErrorKindInstantiate;
    format(
      &wasm_error->message,
      "trapped when instantiating Wasm stdlib module: %.*s",
      (int)message.size, message.data
    );
    goto error;
  }
  // Process the stdlib module's exports.
  for (unsigned i = 0; i < stdlib_symbols_len; i++) {
    self->stdlib_fn_indices[i] = (wasmtime_func_t){.store_id = 0};
  }
  wasmtime_module_exports(stdlib_module, &export_types);
  for (unsigned i = 0; i < export_types.size; i++) {
    wasm_exporttype_t *export_type = export_types.data[i];
    const wasm_name_t *name = wasm_exporttype_name(export_type);

    char *export_name;
    size_t name_len;
    wasmtime_extern_t export = {.kind = WASM_EXTERN_GLOBAL};
    bool exists = wasmtime_instance_export_nth(context, &instance, i, &export_name, &name_len, &export);
    if (!exists) {
      wasm_error->kind = TSWasmErrorKindInstantiate;
      format(&wasm_error->message, "missing Wasm stdlib export: %.*s", (int)name->size, name->data);
      goto error;
    }

    if (ts_wasm_store__is_module_initializer(name)) {
      if (!ts_wasm_store__call_module_initializer(context, &export, &error, &trap)) {
        wasm_error->kind = TSWasmErrorKindInstantiate;
        wasm_format_failure(&wasm_error->message, "Wasm stdlib initializer failed", error, trap);
        goto error;
      }
      continue;
    }

    if (export.kind == WASMTIME_EXTERN_GLOBAL) {
      if (name_eq(name, "__stack_pointer")) {
        self->stack_pointer_global = export.of.global;
      }
    }

    if (export.kind == WASMTIME_EXTERN_FUNC) {
      if (name_eq(name, "reset_heap")) {
        self->builtin_fn_indices.reset_heap = export.of.func;
        continue;
      }

      for (unsigned j = 0; j < stdlib_symbols_len; j++) {
        if (name_eq(name, STDLIB_SYMBOLS[j])) {
          self->stdlib_fn_indices[j] = export.of.func;
          break;
        }
      }
    }
  }

  if (self->builtin_fn_indices.reset_heap.store_id == 0) {
    wasm_error->kind = TSWasmErrorKindInstantiate;
    format(
      &wasm_error->message,
      "missing malloc reset function in Wasm stdlib"
    );
    goto error;
  }

  for (unsigned i = 0; i < stdlib_symbols_len; i++) {
    if (self->stdlib_fn_indices[i].store_id == 0) {
      wasm_error->kind = TSWasmErrorKindInstantiate;
      format(
        &wasm_error->message,
        "missing exported symbol in Wasm stdlib: %s",
        STDLIB_SYMBOLS[i]
      );
      goto error;
    }
  }

  // Add all of the lexer callback functions to the function table. Store their function table
  // indices on the in-memory lexer.
  uint64_t table_index;
  error = wasmtime_table_grow(context, &function_table, lexer_definitions_len, &initializer, &table_index);
  if (error) {
    wasmtime_error_message(error, &message);
    wasm_error->kind = TSWasmErrorKindAllocate;
    format(
      &wasm_error->message,
      "failed to grow Wasm table to initial size: %.*s",
      (int)message.size, message.data
    );
    goto error;
  }
  for (unsigned i = 0; i < lexer_definitions_len; i++) {
    FunctionDefinition *definition = &lexer_definitions[i];
    wasmtime_val_t func_val = {.kind = WASMTIME_FUNCREF, .of.funcref = lexer_funcs[i]};
    error = wasmtime_table_set(context, &function_table, table_index, &func_val);
    if (error) {
      wasm_error->kind = TSWasmErrorKindAllocate;
      wasm_format_failure(&wasm_error->message, "failed to install Wasm lexer callback", error, NULL);
      goto error;
    }
    *(int32_t *)(definition->storage_location) = table_index;
    table_index++;
  }

  self->current_function_table_offset = table_index;
  self->lexer_address = initial_memory_pages * MEMORY_PAGE_SIZE;
  self->current_memory_offset = self->lexer_address + sizeof(LexerInWasmMemory);

  // Grow the memory enough to hold the builtin lexer and serialization buffer.
  uint32_t bytes_needed = sizeof(LexerInWasmMemory) + TREE_SITTER_SERIALIZATION_BUFFER_SIZE;
  uint32_t new_pages_needed = (bytes_needed + MEMORY_PAGE_SIZE - 1) / MEMORY_PAGE_SIZE;
  uint64_t prev_memory_size;
  error = wasmtime_memory_grow(context, &memory, new_pages_needed, &prev_memory_size);
  if (error) {
    wasm_error->kind = TSWasmErrorKindAllocate;
    wasm_format_failure(&wasm_error->message, "failed to grow initial Wasm memory", error, NULL);
    goto error;
  }

  uint8_t *memory_data = wasmtime_memory_data(context, &memory);
  memcpy(&memory_data[self->lexer_address], &lexer, sizeof(lexer));
  wasm_importtype_vec_delete(&import_types);
  wasm_exporttype_vec_delete(&export_types);
  wasmtime_module_delete(stdlib_module);
  ts_free(lexer_funcs);
  return self;

error:
  if (stdlib_module) wasmtime_module_delete(stdlib_module);
  wasmtime_store_delete(store);
  if (self->engine) wasm_engine_delete(self->engine);
  if (self->const_i32_type) wasm_globaltype_delete(self->const_i32_type);
  ts_free(self->stdlib_fn_indices);
  ts_free(self);
  wasm_importtype_vec_delete(&import_types);
  if (memory_type) wasm_memorytype_delete(memory_type);
  if (table_type) wasm_tabletype_delete(table_type);
  if (trap) wasm_trap_delete(trap);
  if (error) wasmtime_error_delete(error);
  wasm_byte_vec_delete(&message);
  wasm_exporttype_vec_delete(&export_types);
  if (imports) ts_free(imports);
  ts_free(lexer_funcs);
  return NULL;
}

void ts_wasm_store_delete(TSWasmStore *self) {
  if (!self) return;
  ts_free(self->stdlib_fn_indices);
  wasm_globaltype_delete(self->const_i32_type);
  wasmtime_store_delete(self->store);
  wasm_engine_delete(self->engine);
  for (unsigned i = 0; i < self->language_instances.size; i++) {
    LanguageWasmInstance *instance = array_get(&self->language_instances, i);
    language_id_delete(instance->language_id);
  }
  array_delete(&self->language_instances);
  ts_free(self);
}

size_t ts_wasm_store_language_count(const TSWasmStore *self) {
  size_t result = 0;
  for (unsigned i = 0; i < self->language_instances.size; i++) {
    const WasmLanguageId *id = array_get(&self->language_instances, i)->language_id;
    if (!atomic_load_u32(&id->is_language_deleted)) {
      result++;
    }
  }
  return result;
}

static uint32_t ts_wasm_store__heap_address(TSWasmStore *self) {
  return self->current_memory_offset + TREE_SITTER_SERIALIZATION_BUFFER_SIZE;
}

static uint32_t ts_wasm_store__serialization_buffer_address(TSWasmStore *self) {
  return self->current_memory_offset;
}

static bool ts_wasm_store__get_function(
  TSWasmStore *self, int32_t index, size_t params, size_t results, bool required,
  wasmtime_func_t *result
) {
  if (!required && index == 0) return true;
  if (index <= 0) return false;
  wasmtime_context_t *context = wasmtime_store_context(self->store);
  wasmtime_val_t value;
  if (!wasmtime_table_get(context, &self->function_table, index, &value) ||
      value.kind != WASMTIME_FUNCREF || !value.of.funcref.store_id) {
    return false;
  }
  wasm_functype_t *type = wasmtime_func_type(context, &value.of.funcref);
  const wasm_valtype_vec_t *p = wasm_functype_params(type);
  const wasm_valtype_vec_t *r = wasm_functype_results(type);
  bool valid = p->size == params && r->size == results;
  for (size_t i = 0; valid && i < p->size; i++) valid = wasm_valtype_kind(p->data[i]) == WASM_I32;
  for (size_t i = 0; valid && i < r->size; i++) valid = wasm_valtype_kind(r->data[i]) == WASM_I32;
  wasm_functype_delete(type);
  if (valid) *result = value.of.funcref;
  return valid;
}

static bool ts_wasm_store__init_functions(
  TSWasmStore *self, const LanguageInWasmMemory *language,
  LanguageWasmInstance *instance, char **message
) {
  bool scanner = language->external_token_count != 0;
  struct {
    const char *name;
    int32_t index;
    size_t params, results;
    bool required;
    wasmtime_func_t *func;
  } functions[] = {
    {"main lexer", language->lex_fn, 2, 1, true, &instance->lex_main_fn},
    {"keyword lexer", language->keyword_lex_fn, 2, 1,
      language->keyword_capture_token != 0, &instance->lex_keyword_fn},
    {"scanner create", language->external_scanner.create, 0, 1, scanner, &instance->scanner_create_fn},
    {"scanner destroy", language->external_scanner.destroy, 1, 0, scanner, &instance->scanner_destroy_fn},
    {"scanner scan", language->external_scanner.scan, 3, 1, scanner, &instance->scanner_scan_fn},
    {"scanner serialize", language->external_scanner.serialize, 2, 1, scanner, &instance->scanner_serialize_fn},
    {"scanner deserialize", language->external_scanner.deserialize, 3, 0, scanner, &instance->scanner_deserialize_fn},
  };
  for (size_t i = 0; i < array_len(functions); i++) {
    if (!ts_wasm_store__get_function(self, functions[i].index, functions[i].params,
                                   functions[i].results, functions[i].required, functions[i].func)) {
      format(message, "invalid Wasm %s function", functions[i].name);
      return false;
    }
  }
  return true;
}

static bool wasm_align_offset(uint32_t offset, uint32_t exponent, uint32_t *result) {
  if (exponent >= 32) return false;
  uint32_t mask = ((uint32_t)1 << exponent) - 1;
  if (offset > UINT32_MAX - mask) return false;
  *result = (offset + mask) & ~mask;
  return true;
}

static bool ts_wasm_store__instantiate(
  TSWasmStore *self,
  wasmtime_module_t *module,
  const char *language_name,
  const WasmDylinkInfo *dylink_info,
  wasmtime_instance_t *result,
  int32_t *language_address,
  char **error_message
) {
  wasmtime_error_t *error = NULL;
  wasm_trap_t *trap = NULL;
  wasm_message_t message = WASM_EMPTY_VEC;
  char *language_function_name = NULL;
  wasmtime_extern_t *imports = NULL;
  wasm_importtype_vec_t import_types = WASM_EMPTY_VEC;
  wasm_exporttype_vec_t export_types = WASM_EMPTY_VEC;
  wasmtime_context_t *context = wasmtime_store_context(self->store);
  uint32_t initial_memory_offset = self->current_memory_offset;
  uint32_t initial_function_table_offset = self->current_function_table_offset;

  uint32_t memory_base, table_base;
  if (!wasm_align_offset(initial_memory_offset, dylink_info->memory_align, &memory_base) ||
      !wasm_align_offset(initial_function_table_offset, dylink_info->table_align, &table_base)) {
    format(error_message, "invalid Wasm dynamic-link alignment");
    goto error;
  }
  uint64_t memory_end = (uint64_t)memory_base + dylink_info->memory_size;
  // The scanner allocator needs word-aligned headers.
  memory_end = (memory_end + 3) & ~(uint64_t)3;
  uint64_t needed_memory = memory_end + TREE_SITTER_SERIALIZATION_BUFFER_SIZE;
  uint64_t table_end = (uint64_t)table_base + dylink_info->table_size;
  if (needed_memory > (uint64_t)MAX_MEMORY_SIZE * MEMORY_PAGE_SIZE || table_end > INT32_MAX) {
    format(error_message, "Wasm dynamic-link region exceeds memory or table limits");
    goto error;
  }

  wasmtime_val_t initializer = {.kind = WASMTIME_FUNCREF};
  uint64_t table_size = wasmtime_table_size(context, &self->function_table);
  if (table_end > table_size) {
    uint64_t old_size;
    error = wasmtime_table_grow(context, &self->function_table, table_end - table_size, &initializer, &old_size);
    if (error) {
      wasm_format_failure(error_message, "failed to grow Wasm function table", error, NULL);
      goto error;
    }
  }
  // The table cannot shrink. Clear slots used by earlier failed loads before reuse.
  for (uint64_t i = table_base; i < table_size && i < table_end; i++) {
    error = wasmtime_table_set(context, &self->function_table, i, &initializer);
    if (error) {
      wasm_format_failure(error_message, "failed to clear Wasm function table", error, NULL);
      goto error;
    }
  }

  size_t memory_size = wasmtime_memory_data_size(context, &self->memory);
  if (needed_memory > memory_size) {
    uint64_t pages = (needed_memory - memory_size + MEMORY_PAGE_SIZE - 1) / MEMORY_PAGE_SIZE;
    uint64_t old_size;
    error = wasmtime_memory_grow(context, &self->memory, pages, &old_size);
    if (error) {
      wasm_format_failure(error_message, "failed to grow Wasm linear memory", error, NULL);
      goto error;
    }
  }

  // Dynamic linking requires zeroed statics, even if a previous load rolled back.
  uint8_t *memory = wasmtime_memory_data(context, &self->memory);
  memset(&memory[initial_memory_offset], 0, (size_t)memory_end - initial_memory_offset);
  self->current_memory_offset = memory_base;
  self->current_function_table_offset = table_base;

  // Construct the language function name as string.
  format(&language_function_name, "tree_sitter_%s", language_name);

  // Build the imports list for the module.
  wasmtime_module_imports(module, &import_types);
  imports = ts_calloc(import_types.size, sizeof(wasmtime_extern_t));

  for (unsigned i = 0; i < import_types.size; i++) {
    const wasm_importtype_t *import_type = import_types.data[i];
    const wasm_name_t *import_name = wasm_importtype_name(import_type);
    if (import_name->size == 0) {
      format(error_message, "empty import name");
      goto error;
    }

    if (ts_wasm_store__provide_builtin_import(self, import_name, &imports[i], &error)) {
      continue;
    }
    if (error) {
      wasm_format_failure(error_message, "failed to allocate Wasm import", error, NULL);
      goto error;
    }

    bool defined_in_stdlib = false;
    for (unsigned j = 0; j < array_len(STDLIB_SYMBOLS); j++) {
      if (name_eq(import_name, STDLIB_SYMBOLS[j])) {
        imports[i] = (wasmtime_extern_t) {.kind = WASMTIME_EXTERN_FUNC, .of.func = self->stdlib_fn_indices[j]};
        defined_in_stdlib = true;
        break;
      }
    }

    if (!defined_in_stdlib) {
      format(
        error_message,
        "invalid import '%.*s'\n",
        (int)import_name->size, import_name->data
      );
      goto error;
    }
  }

  wasmtime_instance_t instance;
  error = wasmtime_instance_new(context, module, imports, import_types.size, &instance, &trap);
  ts_free(imports);
  imports = NULL;
  if (error) {
    wasmtime_error_message(error, &message);
    format(
      error_message,
      "error instantiating Wasm module: %.*s\n",
      (int)message.size, message.data
    );
    goto error;
  }
  if (trap) {
    wasm_trap_message(trap, &message);
    format(
      error_message,
      "trap when instantiating Wasm module: %.*s\n",
      (int)message.size, message.data
    );
    goto error;
  }

  self->current_memory_offset = (uint32_t)memory_end;
  self->current_function_table_offset = (uint32_t)table_end;

  // Process the module's exports.
  bool found_language = false;
  wasmtime_extern_t language_extern;
  wasmtime_module_exports(module, &export_types);
  for (unsigned i = 0; i < export_types.size; i++) {
    wasm_exporttype_t *export_type = export_types.data[i];
    const wasm_name_t *name = wasm_exporttype_name(export_type);

    size_t name_len;
    char *export_name;
    wasmtime_extern_t export = {.kind = WASM_EXTERN_GLOBAL};
    bool exists = wasmtime_instance_export_nth(context, &instance, i, &export_name, &name_len, &export);
    if (!exists) {
      format(error_message, "missing Wasm module export: %.*s", (int)name->size, name->data);
      goto error;
    }
    if (ts_wasm_store__is_module_initializer(name)) {
      if (!ts_wasm_store__call_module_initializer(context, &export, &error, &trap)) {
        wasm_format_failure(error_message, "Wasm module initializer failed", error, trap);
        goto error;
      }
    } else if (name_eq(name, language_function_name)) {
      if (export.kind != WASMTIME_EXTERN_FUNC) {
        format(error_message, "Wasm language export is not a function: %s", language_function_name);
        goto error;
      }
      language_extern = export;
      found_language = true;
    }
  }

  if (!found_language) {
    format(
      error_message,
      "module did not contain language function: %s",
      language_function_name
    );
    goto error;
  }

  // Invoke the language function to get the static address of the language object.
  wasmtime_func_t language_func = language_extern.of.func;
  wasmtime_val_t language_address_val;
  error = wasmtime_func_call(context, &language_func, NULL, 0, &language_address_val, 1, &trap);
  if (error || trap) {
    wasm_format_failure(error_message, language_function_name, error, trap);
    goto error;
  }

  if (language_address_val.kind != WASMTIME_I32) {
    format(
      error_message,
      "language function did not return an integer: %s\n",
      language_function_name
    );
    goto error;
  }

  wasm_exporttype_vec_delete(&export_types);
  wasm_importtype_vec_delete(&import_types);
  ts_free(language_function_name);
  *result = instance;
  *language_address = language_address_val.of.i32;
  return true;

error:
  self->current_memory_offset = initial_memory_offset;
  self->current_function_table_offset = initial_function_table_offset;
  wasm_exporttype_vec_delete(&export_types);
  wasm_importtype_vec_delete(&import_types);
  ts_free(language_function_name);
  wasm_byte_vec_delete(&message);
  if (error) wasmtime_error_delete(error);
  if (trap) wasm_trap_delete(trap);
  if (imports) ts_free(imports);
  return false;
}

static bool ts_wasm_store__sentinel_lex_fn(TSLexer *_lexer, TSStateId state) {
  return false;
}

const TSLanguage *ts_wasm_store_load_language(
  TSWasmStore *self,
  const char *language_name,
  const char *wasm,
  uint32_t wasm_len,
  TSWasmError *wasm_error
) {
  WasmDylinkInfo dylink_info;
  wasmtime_module_t *module = NULL;
  wasmtime_error_t *error = NULL;
  TSWasmLanguage *result = NULL;
  TSLanguage *language = NULL;
  StringData symbol_name_buffer = array_new();
  StringData field_name_buffer = array_new();
  uint32_t initial_memory_offset = self->current_memory_offset;
  uint32_t initial_function_table_offset = self->current_function_table_offset;
  wasm_error->kind = TSWasmErrorKindNone;

  if (!wasm_dylink_info__parse((const unsigned char *)wasm, wasm_len, &dylink_info)) {
    wasm_error->kind = TSWasmErrorKindParse;
    format(&wasm_error->message, "failed to parse dylink section of Wasm module");
    goto error;
  }

  // Compile the Wasm code.
  error = wasmtime_module_new(self->engine, (const uint8_t *)wasm, wasm_len, &module);
  if (error) {
    wasm_message_t message;
    wasmtime_error_message(error, &message);
    wasm_error->kind = TSWasmErrorKindCompile;
    format(&wasm_error->message, "error compiling Wasm module: %.*s", (int)message.size, message.data);
    wasm_byte_vec_delete(&message);
    goto error;
  }

  // Instantiate the module in this store.
  wasmtime_instance_t instance;
  int32_t language_address;
  if (!ts_wasm_store__instantiate(
    self,
    module,
    language_name,
    &dylink_info,
    &instance,
    &language_address,
    &wasm_error->message
  )) {
    wasm_error->kind = TSWasmErrorKindInstantiate;
    goto error;
  }

  wasmtime_context_t *context = wasmtime_store_context(self->store);
  const uint8_t *memory = wasmtime_memory_data(context, &self->memory);
  WasmMemory wasm_memory = {
    .data = memory,
    .size = self->current_memory_offset,
    .start = initial_memory_offset,
  };
  uint32_t abi_version;
  if (!wasm_memory__read(&wasm_memory, language_address, &abi_version, sizeof(abi_version))) {
    goto invalid_language_memory;
  }
  if (
    abi_version < TREE_SITTER_MIN_COMPATIBLE_LANGUAGE_VERSION ||
    abi_version > TREE_SITTER_LANGUAGE_VERSION
  ) {
    wasm_error->kind = TSWasmErrorKindInstantiate;
    format(
      &wasm_error->message,
      "incompatible language ABI version %u; expected between %u and %u",
      abi_version,
      TREE_SITTER_MIN_COMPATIBLE_LANGUAGE_VERSION,
      TREE_SITTER_LANGUAGE_VERSION
    );
    goto error;
  }

  // Copy all of the static data out of the language object in Wasm memory,
  // constructing a native language object.
  LanguageInWasmMemory wasm_language;
  bool valid_wasm_memory = true;
  if (!wasm_memory__read_language(&wasm_memory, language_address, abi_version, &wasm_language)) {
    goto invalid_language_memory;
  }

  uint64_t symbol_count = (uint64_t)wasm_language.symbol_count + wasm_language.alias_count;
  uint64_t parse_entries = (uint64_t)wasm_language.large_state_count * wasm_language.symbol_count;
  if (!wasm_language.symbol_count || symbol_count > ts_builtin_sym_error_repeat ||
      !wasm_language.token_count || wasm_language.token_count > wasm_language.symbol_count ||
      wasm_language.external_token_count > wasm_language.token_count ||
      wasm_language.keyword_capture_token >= wasm_language.token_count ||
      wasm_language.state_count < 2 || wasm_language.state_count > (uint32_t)UINT16_MAX + 1 ||
      wasm_language.large_state_count > wasm_language.state_count ||
      wasm_language.production_id_count > (uint32_t)UINT16_MAX + 1 ||
      wasm_language.field_count > UINT16_MAX ||
      wasm_language.supertype_count > symbol_count ||
      parse_entries > SIZE_MAX / sizeof(uint16_t)) {
    goto invalid_language_memory;
  }
  size_t action_bytes = 0;
  size_t small_table_bytes = 0;

  bool has_supertypes =
    wasm_language.abi_version >= LANGUAGE_VERSION_WITH_RESERVED_WORDS &&
    wasm_language.supertype_count > 0;

  int32_t addresses[] = {
    wasm_language.parse_table,
    wasm_language.small_parse_table,
    wasm_language.small_parse_table_map,
    wasm_language.parse_actions,
    wasm_language.symbol_names,
    wasm_language.field_names,
    wasm_language.field_map_slices,
    wasm_language.field_map_entries,
    wasm_language.symbol_metadata,
    wasm_language.public_symbol_map,
    wasm_language.alias_map,
    wasm_language.alias_sequences,
    wasm_language.lex_modes,
    wasm_language.primary_state_ids,
    wasm_language.name,
    wasm_language.reserved_words,
    has_supertypes ? wasm_language.supertype_symbols : 0,
    has_supertypes ? wasm_language.supertype_map_entries : 0,
    has_supertypes ? wasm_language.supertype_map_slices : 0,
    wasm_language.external_token_count > 0 ? wasm_language.external_scanner.states : 0,
    wasm_language.external_token_count > 0 ? wasm_language.external_scanner.symbol_map : 0,
    language_address,
    self->current_memory_offset,
  };
  uint32_t address_count = array_len(addresses);

  result = ts_calloc(1, sizeof(TSWasmLanguage));
  language = &result->language;
  *language = (TSLanguage) {
    .abi_version = wasm_language.abi_version,
    .symbol_count = wasm_language.symbol_count,
    .alias_count = wasm_language.alias_count,
    .token_count = wasm_language.token_count,
    .external_token_count = wasm_language.external_token_count,
    .state_count = wasm_language.state_count,
    .large_state_count = wasm_language.large_state_count,
    .production_id_count = wasm_language.production_id_count,
    .field_count = wasm_language.field_count,
    .supertype_count = wasm_language.supertype_count,
    .max_alias_sequence_length = wasm_language.max_alias_sequence_length,
    .keyword_capture_token = wasm_language.keyword_capture_token,
    .metadata = wasm_language.metadata,
    .parse_table = copy(
      &wasm_memory,
      wasm_language.parse_table,
      (size_t)parse_entries * sizeof(uint16_t),
      &valid_wasm_memory
    ),
    .parse_actions = copy_unsized_static_array(
      &wasm_memory,
      wasm_language.parse_actions,
      addresses,
      address_count,
      &action_bytes,
      &valid_wasm_memory
    ),
    .symbol_names = copy_strings(
      &wasm_memory,
      wasm_language.symbol_names,
      (size_t)symbol_count,
      &symbol_name_buffer,
      &valid_wasm_memory
    ),
    .symbol_metadata = copy(
      &wasm_memory,
      wasm_language.symbol_metadata,
      (size_t)symbol_count * sizeof(TSSymbolMetadata),
      &valid_wasm_memory
    ),
    .public_symbol_map = copy(
      &wasm_memory,
      wasm_language.public_symbol_map,
      (size_t)symbol_count * sizeof(TSSymbol),
      &valid_wasm_memory
    ),
    .lex_modes = copy(
      &wasm_memory,
      wasm_language.lex_modes,
      (size_t)wasm_language.state_count * (abi_version >= LANGUAGE_VERSION_WITH_RESERVED_WORDS
        ? sizeof(TSLexerMode) : sizeof(TSLexMode)),
      &valid_wasm_memory
    ),
  };
  if (!valid_wasm_memory) goto invalid_language_memory;

  for (size_t i = 0; i < (size_t)symbol_count; i++) {
    if (!language->symbol_names[i] || language->public_symbol_map[i] >= symbol_count) {
      goto invalid_language_memory;
    }
  }

  if (language->field_count > 0) {
    if (!language->production_id_count) goto invalid_language_memory;
    language->field_map_slices = copy(
      &wasm_memory,
      wasm_language.field_map_slices,
      wasm_language.production_id_count * sizeof(TSMapSlice),
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;

    // Determine the number of field map entries by finding the greatest index
    // in any of the slices.
    uint32_t field_map_entry_count = 0;
    for (uint32_t i = 0; i < wasm_language.production_id_count; i++) {
      TSMapSlice slice = language->field_map_slices[i];
      uint32_t slice_end = slice.index + slice.length;
      if (slice_end > field_map_entry_count) {
        field_map_entry_count = slice_end;
      }
    }

    language->field_map_entries = copy(
      &wasm_memory,
      wasm_language.field_map_entries,
      field_map_entry_count * sizeof(TSFieldMapEntry),
      &valid_wasm_memory
    );
    language->field_names = copy_strings(
      &wasm_memory,
      wasm_language.field_names,
      wasm_language.field_count + 1,
      &field_name_buffer,
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;
  }

  if (has_supertypes) {
    language->supertype_symbols = copy(
      &wasm_memory,
      wasm_language.supertype_symbols,
      wasm_language.supertype_count * sizeof(TSSymbol),
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;

    // Slices are indexed by symbol ID, so their count is the greatest supertype
    // ID plus one, rather than the number of supertypes.
    uint32_t supertype_map_slice_count = 0;
    for (uint32_t i = 0; i < language->supertype_count; i++) {
      TSSymbol supertype = language->supertype_symbols[i];
      if (supertype >= symbol_count) goto invalid_language_memory;
      uint32_t slice_count = supertype + 1;
      if (slice_count > supertype_map_slice_count) {
        supertype_map_slice_count = slice_count;
      }
    }

    language->supertype_map_slices = copy(
      &wasm_memory,
      wasm_language.supertype_map_slices,
      supertype_map_slice_count * sizeof(TSMapSlice),
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;

    // Entries are indexed by slice offsets, so their count is the greatest
    // slice end. The greatest supertype ID need not have the greatest slice end.
    uint32_t supertype_map_entry_count = 0;
    for (uint32_t i = 0; i < language->supertype_count; i++) {
      TSSymbol supertype = language->supertype_symbols[i];
      TSMapSlice slice = language->supertype_map_slices[supertype];
      uint32_t slice_end = slice.index + slice.length;
      if (slice_end > supertype_map_entry_count) {
        supertype_map_entry_count = slice_end;
      }
    }

    language->supertype_map_entries = copy(
      &wasm_memory,
      wasm_language.supertype_map_entries,
      supertype_map_entry_count * sizeof(TSSymbol),
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;
  }

  if (wasm_language.alias_map) {
    // The alias map contains symbols, alias counts, and aliases, terminated by a null symbol.
    int32_t alias_map_size = 0;
    for (;;) {
      TSSymbol symbol;
      if (!wasm_memory__read(&wasm_memory, wasm_language.alias_map + alias_map_size, &symbol, sizeof(symbol))) {
        goto invalid_language_memory;
      }
      alias_map_size += sizeof(TSSymbol);
      if (symbol == 0) break;
      if (symbol >= language->symbol_count) goto invalid_language_memory;
      uint16_t value_count;
      if (!wasm_memory__read(&wasm_memory, wasm_language.alias_map + alias_map_size, &value_count, sizeof(value_count))) {
        goto invalid_language_memory;
      }
      alias_map_size += sizeof(uint16_t);
      for (uint16_t i = 0; i < value_count; i++) {
        TSSymbol alias;
        if (!wasm_memory__read(&wasm_memory, wasm_language.alias_map + alias_map_size, &alias, sizeof(alias)) ||
            alias >= symbol_count) {
          goto invalid_language_memory;
        }
        alias_map_size += sizeof(alias);
      }
    }
    language->alias_map = copy(
      &wasm_memory,
      wasm_language.alias_map,
      alias_map_size,
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;
  } else if (language->alias_count) {
    goto invalid_language_memory;
  } else {
    // Native consumers always expect the alias map sentinel, even without aliases.
    language->alias_map = ts_calloc(1, sizeof(TSSymbol));
  }

  if (language->max_alias_sequence_length > 0 && language->production_id_count > 0) {
    uint64_t count = (uint64_t)wasm_language.production_id_count * wasm_language.max_alias_sequence_length;
    if (count > SIZE_MAX / sizeof(TSSymbol)) goto invalid_language_memory;
    language->alias_sequences = copy(
      &wasm_memory,
      wasm_language.alias_sequences,
      (size_t)count * sizeof(TSSymbol),
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;
    for (size_t i = 0; i < count; i++) {
      if (language->alias_sequences[i] >= symbol_count) goto invalid_language_memory;
    }
  }

  if (language->state_count > language->large_state_count) {
    uint32_t small_state_count = wasm_language.state_count - wasm_language.large_state_count;
    language->small_parse_table_map = copy(
      &wasm_memory,
      wasm_language.small_parse_table_map,
      small_state_count * sizeof(uint32_t),
      &valid_wasm_memory
    );
    language->small_parse_table = copy_unsized_static_array(
      &wasm_memory,
      wasm_language.small_parse_table,
      addresses,
      address_count,
      &small_table_bytes,
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;
  }

  if (!wasm_language__valid_parse_tables(language, action_bytes, small_table_bytes)) {
    goto invalid_language_memory;
  }

  if (language->abi_version >= LANGUAGE_VERSION_WITH_PRIMARY_STATES) {
    language->primary_state_ids = copy(
      &wasm_memory,
      wasm_language.primary_state_ids,
      wasm_language.state_count * sizeof(TSStateId),
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;
    for (uint32_t i = 0; i < language->state_count; i++) {
      if (language->primary_state_ids[i] >= language->state_count) goto invalid_language_memory;
    }
  }

  if (language->abi_version >= LANGUAGE_VERSION_WITH_RESERVED_WORDS) {
    language->name = copy_string(&wasm_memory, wasm_language.name, &valid_wasm_memory);
    if (!valid_wasm_memory) goto invalid_language_memory;
    language->max_reserved_word_set_size = wasm_language.max_reserved_word_set_size;

    // Determine the number of reserved word sets by finding the maximum
    // reserved_word_set_id across all lex modes.
    uint16_t max_reserved_word_set_id = 0;
    for (uint32_t i = 0; i < wasm_language.state_count; i++) {
      uint16_t id = language->lex_modes[i].reserved_word_set_id;
      if (id > max_reserved_word_set_id) max_reserved_word_set_id = id;
    }

    if (max_reserved_word_set_id > 0 && language->max_reserved_word_set_size > 0) {
      uint64_t reserved_word_count =
        ((uint64_t)max_reserved_word_set_id + 1) * language->max_reserved_word_set_size;
      if (reserved_word_count > SIZE_MAX / sizeof(TSSymbol)) goto invalid_language_memory;
      language->reserved_words = copy(
          &wasm_memory,
          wasm_language.reserved_words,
          (size_t)reserved_word_count * sizeof(TSSymbol),
          &valid_wasm_memory
      );
      if (!valid_wasm_memory) goto invalid_language_memory;
    }
  }

  if (!wasm_language__valid_external_states(&wasm_memory, language, wasm_language.external_scanner.states)) {
    goto invalid_language_memory;
  }
  if (language->external_token_count > 0) {
    language->external_scanner.symbol_map = copy(
      &wasm_memory,
      wasm_language.external_scanner.symbol_map,
      wasm_language.external_token_count * sizeof(TSSymbol),
      &valid_wasm_memory
    );
    if (!valid_wasm_memory) goto invalid_language_memory;
    for (uint32_t i = 0; i < language->external_token_count; i++) {
      if (language->external_scanner.symbol_map[i] >= language->token_count) goto invalid_language_memory;
    }
    language->external_scanner.states = (void *)(uintptr_t)wasm_language.external_scanner.states;
  }

  LanguageWasmInstance language_instance = {
    .instance = instance,
    .external_states_address = wasm_language.external_scanner.states,
  };
  if (!ts_wasm_store__init_functions(self, &wasm_language, &language_instance, &wasm_error->message)) {
    wasm_error->kind = TSWasmErrorKindInstantiate;
    goto error;
  }

  size_t name_len = strlen(language_name);
  char *name = ts_malloc(name_len + 1);
  memcpy(name, language_name, name_len);
  name[name_len] = '\0';

  result->ref_count = 1;
  result->language_id = language_id_new();
  result->module = module;
  result->name = name;
  result->symbol_name_buffer = symbol_name_buffer.contents;
  result->field_name_buffer = field_name_buffer.contents;
  result->dylink_info = dylink_info;

  // The lex function is not called for Wasm languages. Use a sentinel to mark
  // this language as Wasm-based.
  language->lex_fn = ts_wasm_store__sentinel_lex_fn;
  language->keyword_lex_fn = NULL;

  // Clear out any instances of languages that have been deleted.
  for (unsigned i = 0; i < self->language_instances.size; i++) {
    WasmLanguageId *id = array_get(&self->language_instances, i)->language_id;
    if (atomic_load_u32(&id->is_language_deleted)) {
      language_id_delete(id);
      array_erase(&self->language_instances, i);
      i--;
    }
  }

  // Store this store's validated function handles for this language module.
  language_instance.language_id = language_id_clone(result->language_id);
  array_push(&self->language_instances, language_instance);

  return language;

invalid_language_memory:
  wasm_error->kind = TSWasmErrorKindInstantiate;
  format(&wasm_error->message, "invalid Wasm language memory or table metadata");
  goto error;

error:
  self->current_memory_offset = initial_memory_offset;
  self->current_function_table_offset = initial_function_table_offset;
  delete_partially_loaded_language(result, &symbol_name_buffer, &field_name_buffer);
  if (module) wasmtime_module_delete(module);
  if (error) wasmtime_error_delete(error);
  return NULL;
}

static void ts_wasm_store__set_error(TSWasmStore *, const char *, const char *, size_t);

static bool ts_wasm_store_add_language(
  TSWasmStore *self,
  const TSLanguage *language,
  uint32_t *index
) {
  wasmtime_context_t *context = wasmtime_store_context(self->store);
  const TSWasmLanguage *language_data = ts_language__wasm_language(language);

  // Search for this store's instance of the language module. Also clear out any
  // instances of languages that have been deleted.
  bool exists = false;
  for (unsigned i = 0; i < self->language_instances.size; i++) {
    WasmLanguageId *id = array_get(&self->language_instances, i)->language_id;
    if (atomic_load_u32(&id->is_language_deleted)) {
      language_id_delete(id);
      array_erase(&self->language_instances, i);
      i--;
    } else if (id == language_data->language_id) {
      exists = true;
      *index = i;
    }
  }

  // If the language module has not been instantiated in this store, then add
  // it to this store.
  if (!exists) {
    uint32_t initial_memory_offset = self->current_memory_offset;
    uint32_t initial_function_table_offset = self->current_function_table_offset;
    *index = self->language_instances.size;
    char *message = NULL;
    wasmtime_instance_t instance;
    int32_t language_address;
    if (!ts_wasm_store__instantiate(
      self,
      language_data->module,
      language_data->name,
      &language_data->dylink_info,
      &instance,
      &language_address,
      &message
    )) {
      ts_wasm_store__set_error(self, "instantiate language", message, strlen(message));
      ts_free(message);
      return false;
    }

    LanguageInWasmMemory wasm_language;
    const uint8_t *memory = wasmtime_memory_data(context, &self->memory);
    WasmMemory wasm_memory = {
      .data = memory,
      .size = self->current_memory_offset,
      .start = initial_memory_offset,
    };
    LanguageWasmInstance language_instance = {.instance = instance};
    if (!wasm_memory__read_language(&wasm_memory, language_address, language->abi_version, &wasm_language) ||
        wasm_language.external_token_count != language->external_token_count ||
        wasm_language.keyword_capture_token != language->keyword_capture_token ||
        !wasm_language__valid_external_states(&wasm_memory, language, wasm_language.external_scanner.states)) {
      format(&message, "invalid language metadata in new Wasm store");
    } else if (ts_wasm_store__init_functions(self, &wasm_language, &language_instance, &message)) {
      language_instance.language_id = language_id_clone(language_data->language_id);
      language_instance.external_states_address = wasm_language.external_scanner.states;
      array_push(&self->language_instances, language_instance);
      return true;
    }

    self->current_memory_offset = initial_memory_offset;
    self->current_function_table_offset = initial_function_table_offset;
    ts_wasm_store__set_error(self, "load language", message, strlen(message));
    ts_free(message);
    return false;
  }

  return true;
}

static void ts_wasm_store__set_error(TSWasmStore *self, const char *operation, const char *detail, size_t length) {
  if (self->has_error) return;
  self->has_error = true;
  snprintf(self->error_message, sizeof(self->error_message), "Wasm %s (%.96s): %.*s",
           operation, self->current_language_name ? self->current_language_name : "no language",
           (int)(length < 320 ? length : 320), detail);
}

static void ts_wasm_store__record_failure(
  TSWasmStore *self, const char *operation, wasmtime_error_t *error, wasm_trap_t *trap
) {
  if (!self->has_error) {
    wasm_message_t message = WASM_EMPTY_VEC;
    if (error) wasmtime_error_message(error, &message);
    else wasm_trap_message(trap, &message);
    const char *detail = message.size ? message.data : "no Wasmtime diagnostic";
    ts_wasm_store__set_error(self, operation, detail, message.size ? message.size : strlen(detail));
    wasm_byte_vec_delete(&message);
  }
  if (error) wasmtime_error_delete(error);
  if (trap) wasm_trap_delete(trap);
}

static bool ts_wasm_store_reset_heap(TSWasmStore *self) {
  wasmtime_context_t *context = wasmtime_store_context(self->store);
  wasmtime_func_t *func = &self->builtin_fn_indices.reset_heap;
  wasm_trap_t *trap = NULL;
  wasmtime_val_t args[1] = {
    {.of.i32 = ts_wasm_store__heap_address(self), .kind = WASMTIME_I32},
  };

  wasmtime_error_t *error = wasmtime_func_call(context, func, args, 1, NULL, 0, &trap);
  if (error || trap) {
    ts_wasm_store__record_failure(self, "reset scanner heap", error, trap);
    return false;
  }
  return true;
}

bool ts_wasm_store_start(TSWasmStore *self, TSLexer *lexer, const TSLanguage *language) {
  const TSWasmLanguage *wasm_language = ts_language__wasm_language(language);
  // Do not rewind the allocator under a suspended parse's scanner.
  if (self->current_lexer == lexer &&
      self->current_instance.language_id == wasm_language->language_id) {
    return !self->has_error;
  }

  self->current_lexer = NULL;
  self->current_instance = (LanguageWasmInstance){0};
  self->current_language_name = wasm_language->name;
  self->has_error = false;
  uint32_t instance_index;
  if (!ts_wasm_store_add_language(self, language, &instance_index)) {
    const char *detail = "could not instantiate language";
    ts_wasm_store__set_error(self, "start", detail, strlen(detail));
    self->current_language_name = NULL;
    return false;
  }
  if (!ts_wasm_store_reset_heap(self)) {
    self->current_language_name = NULL;
    return false;
  }
  self->current_lexer = lexer;
  self->current_instance = *array_get(&self->language_instances, instance_index);
  return true;
}

void ts_wasm_store_reset(TSWasmStore *self) {
  self->current_lexer = NULL;
  self->current_instance = (LanguageWasmInstance){0};
  self->current_language_name = NULL;
  self->has_error = false;
  ts_wasm_store_reset_heap(self);
}

static void ts_wasm_store__call(
  TSWasmStore *self,
  const char *operation,
  wasmtime_func_t *func,
  wasmtime_val_raw_t *args_and_results,
  size_t args_and_results_len
) {
  wasmtime_context_t *context = wasmtime_store_context(self->store);
  wasm_trap_t *trap = NULL;
  wasmtime_error_t *error = wasmtime_func_call_unchecked(context, func, args_and_results, args_and_results_len, &trap);
  if (error || trap) ts_wasm_store__record_failure(self, operation, error, trap);
}

// The data fields of TSLexer, without the function pointers.
//
// This portion of the struct needs to be copied in and out
// of Wasm memory before and after calling a scan function.
typedef struct {
  int32_t lookahead;
  TSSymbol result_symbol;
} TSLexerDataPrefix;

static bool ts_wasm_store__call_lex_function(
  TSWasmStore *self, const char *operation, wasmtime_func_t *func, TSStateId state
) {
  wasmtime_context_t *context = wasmtime_store_context(self->store);
  uint8_t *memory_data = wasmtime_memory_data(context, &self->memory);
  memcpy(
    &memory_data[self->lexer_address],
    self->current_lexer,
    sizeof(TSLexerDataPrefix)
  );

  wasmtime_val_raw_t args[2] = {
    {.i32 = self->lexer_address},
    {.i32 = state},
  };
  ts_wasm_store__call(self, operation, func, args, 2);
  if (self->has_error) return false;
  bool result = args[0].i32;

  memory_data = wasmtime_memory_data(context, &self->memory);
  memcpy(
    self->current_lexer,
    &memory_data[self->lexer_address],
    sizeof(TSLexerDataPrefix)
  );
  return result;
}

bool ts_wasm_store_call_lex_main(TSWasmStore *self, TSStateId state) {
  return ts_wasm_store__call_lex_function(
    self,
    "main lexer",
    &self->current_instance.lex_main_fn,
    state
  );
}

bool ts_wasm_store_call_lex_keyword(TSWasmStore *self, TSStateId state) {
  if (!self->current_instance.lex_keyword_fn.store_id) return false;
  return ts_wasm_store__call_lex_function(
    self,
    "keyword lexer",
    &self->current_instance.lex_keyword_fn,
    state
  );
}

uint32_t ts_wasm_store_call_scanner_create(TSWasmStore *self) {
  wasmtime_val_raw_t args[1] = {{.i32 = 0}};
  ts_wasm_store__call(self, "scanner create", &self->current_instance.scanner_create_fn, args, 1);
  if (self->has_error) return 0;
  return args[0].i32;
}

void ts_wasm_store_call_scanner_destroy(TSWasmStore *self, uint32_t scanner_address) {
  if (self->current_instance.scanner_destroy_fn.store_id) {
    wasmtime_val_raw_t args[1] = {{.i32 = scanner_address}};
    ts_wasm_store__call(self, "scanner destroy", &self->current_instance.scanner_destroy_fn, args, 1);
  }
}

bool ts_wasm_store_call_scanner_scan(
  TSWasmStore *self,
  uint32_t scanner_address,
  uint32_t valid_tokens_ix
) {
  wasmtime_context_t *context = wasmtime_store_context(self->store);
  uint8_t *memory_data = wasmtime_memory_data(context, &self->memory);

  memcpy(
    &memory_data[self->lexer_address],
    self->current_lexer,
    sizeof(TSLexerDataPrefix)
  );

  uint32_t valid_tokens_address =
    self->current_instance.external_states_address +
    (valid_tokens_ix * sizeof(bool));
  wasmtime_val_raw_t args[3] = {
    {.i32 = scanner_address},
    {.i32 = self->lexer_address},
    {.i32 = valid_tokens_address}
  };
  ts_wasm_store__call(self, "scanner scan", &self->current_instance.scanner_scan_fn, args, 3);
  if (self->has_error) return false;

  memory_data = wasmtime_memory_data(context, &self->memory);
  memcpy(
    self->current_lexer,
    &memory_data[self->lexer_address],
    sizeof(TSLexerDataPrefix)
  );
  return args[0].i32;
}

uint32_t ts_wasm_store_call_scanner_serialize(
  TSWasmStore *self,
  uint32_t scanner_address,
  char *buffer
) {
  wasmtime_context_t *context = wasmtime_store_context(self->store);
  uint32_t serialization_buffer_address = ts_wasm_store__serialization_buffer_address(self);

  wasmtime_val_raw_t args[2] = {
    {.i32 = scanner_address},
    {.i32 = serialization_buffer_address},
  };
  ts_wasm_store__call(self, "scanner serialize", &self->current_instance.scanner_serialize_fn, args, 2);
  if (self->has_error) return 0;

  uint32_t length = args[0].i32;
  if (length > TREE_SITTER_SERIALIZATION_BUFFER_SIZE) {
    const char *detail = "serialized state exceeds buffer size";
    ts_wasm_store__set_error(self, "scanner serialize", detail, strlen(detail));
    return 0;
  }

  if (length > 0) {
    const uint8_t *memory_data = wasmtime_memory_data(context, &self->memory);
    memcpy(
      buffer,
      &memory_data[serialization_buffer_address],
      length
    );
  }
  return length;
}

void ts_wasm_store_call_scanner_deserialize(
  TSWasmStore *self,
  uint32_t scanner_address,
  const char *buffer,
  unsigned length
) {
  wasmtime_context_t *context = wasmtime_store_context(self->store);
  uint8_t *memory_data = wasmtime_memory_data(context, &self->memory);
  uint32_t serialization_buffer_address = ts_wasm_store__serialization_buffer_address(self);

  if (length > TREE_SITTER_SERIALIZATION_BUFFER_SIZE) {
    const char *detail = "serialized state exceeds buffer size";
    ts_wasm_store__set_error(self, "scanner deserialize", detail, strlen(detail));
    return;
  }
  if (length > 0) {
    memcpy(
      &memory_data[serialization_buffer_address],
      buffer,
      length
    );
  }

  wasmtime_val_raw_t args[3] = {
    {.i32 = scanner_address},
    {.i32 = serialization_buffer_address},
    {.i32 = length},
  };
  ts_wasm_store__call(self, "scanner deserialize", &self->current_instance.scanner_deserialize_fn, args, 3);
}

bool ts_wasm_store_has_error(const TSWasmStore *self) {
  return self->has_error;
}

const char *ts_wasm_store_error(const TSWasmStore *self) {
  return self && self->has_error ? self->error_message : NULL;
}

bool ts_language_is_wasm(const TSLanguage *self) {
  return self->lex_fn == ts_wasm_store__sentinel_lex_fn;
}

void ts_wasm_language_retain(const TSLanguage *self) {
  TSWasmLanguage *language = ts_language__wasm_language(self);
  ts_assert(atomic_load_u32(&language->ref_count) > 0);
  atomic_inc(&language->ref_count);
}

void ts_wasm_language_release(const TSLanguage *self) {
  TSWasmLanguage *language = ts_language__wasm_language(self);
  ts_assert(atomic_load_u32(&language->ref_count) > 0);
  if (atomic_dec(&language->ref_count) == 0) {
    // Update the language id to reflect that the language is deleted. This allows any Wasm stores
    // that hold Wasm instances for this language to delete those instances.
    atomic_inc(&language->language_id->is_language_deleted);
    language_id_delete(language->language_id);

    ts_free((void *)language->field_name_buffer);
    ts_free((void *)language->symbol_name_buffer);
    ts_free((void *)language->name);
    wasmtime_module_delete(language->module);

    ts_free((void *)self->alias_map);
    ts_free((void *)self->alias_sequences);
    ts_free((void *)self->external_scanner.symbol_map);
    ts_free((void *)self->field_map_entries);
    ts_free((void *)self->field_map_slices);
    ts_free((void *)self->supertype_symbols);
    ts_free((void *)self->supertype_map_entries);
    ts_free((void *)self->supertype_map_slices);
    ts_free((void *)self->field_names);
    ts_free((void *)self->lex_modes);
    ts_free((void *)self->name);
    ts_free((void *)self->reserved_words);
    ts_free((void *)self->parse_actions);
    ts_free((void *)self->parse_table);
    ts_free((void *)self->primary_state_ids);
    ts_free((void *)self->public_symbol_map);
    ts_free((void *)self->small_parse_table);
    ts_free((void *)self->small_parse_table_map);
    ts_free((void *)self->symbol_metadata);
    ts_free((void *)self->symbol_names);
    ts_free((void *)self);
  }
}

#ifdef _MSC_VER
#pragma warning(pop)
#elif defined(__GNUC__) || defined(__clang__)
#pragma GCC diagnostic pop
#endif

#else

// If the Wasm feature is not enabled, define dummy versions of all of the
// Wasm-related functions.

void ts_wasm_store_delete(TSWasmStore *self) {
  (void)self;
}

bool ts_wasm_store_start(
  TSWasmStore *self,
  TSLexer *lexer,
  const TSLanguage *language
) {
  (void)self;
  (void)lexer;
  (void)language;
  return false;
}

void ts_wasm_store_reset(TSWasmStore *self) {
  (void)self;
}

bool ts_wasm_store_call_lex_main(TSWasmStore *self, TSStateId state) {
  (void)self;
  (void)state;
  return false;
}

bool ts_wasm_store_call_lex_keyword(TSWasmStore *self, TSStateId state) {
  (void)self;
  (void)state;
  return false;
}

uint32_t ts_wasm_store_call_scanner_create(TSWasmStore *self) {
  (void)self;
  return 0;
}

void ts_wasm_store_call_scanner_destroy(
  TSWasmStore *self,
  uint32_t scanner_address
) {
  (void)self;
  (void)scanner_address;
}

bool ts_wasm_store_call_scanner_scan(
  TSWasmStore *self,
  uint32_t scanner_address,
  uint32_t valid_tokens_ix
) {
  (void)self;
  (void)scanner_address;
  (void)valid_tokens_ix;
  return false;
}

uint32_t ts_wasm_store_call_scanner_serialize(
  TSWasmStore *self,
  uint32_t scanner_address,
  char *buffer
) {
  (void)self;
  (void)scanner_address;
  (void)buffer;
  return 0;
}

void ts_wasm_store_call_scanner_deserialize(
  TSWasmStore *self,
  uint32_t scanner_address,
  const char *buffer,
  unsigned length
) {
  (void)self;
  (void)scanner_address;
  (void)buffer;
  (void)length;
}

bool ts_wasm_store_has_error(const TSWasmStore *self) {
  (void)self;
  return false;
}

const char *ts_wasm_store_error(const TSWasmStore *self) {
  (void)self;
  return NULL;
}

bool ts_language_is_wasm(const TSLanguage *self) {
  (void)self;
  return false;
}

void ts_wasm_language_retain(const TSLanguage *self) {
  (void)self;
}

void ts_wasm_language_release(const TSLanguage *self) {
  (void)self;
}

#endif
