// Scanner-oriented stdio compatibility functions. Formatting writes to memory,
// while stream operations intentionally perform no I/O.
//
// Supported conversions: d, i, u, o, x, X (with hh, h, l, ll, or z),
// narrow c and s, p (lowercase 0x-prefixed hex), and %%. Width and precision
// can be given as literals or *, subject to the conversion's usual rules.
// Unsupported conversions stop formatting and return -1.

#include <limits.h>
#include <stdio.h>
#include <string.h>

typedef struct {
  bool left_justify;   // -
  bool zero_pad;       // 0
  bool show_sign;      // +
  bool space_prefix;   // ' '
  bool alternate_form; // #
  bool width_from_arg;
  bool precision_from_arg;
} format_flags_t;

typedef enum {
  FORMAT_DEFAULT,
  FORMAT_CHAR,
  FORMAT_SHORT,
  FORMAT_LONG,
  FORMAT_LONG_LONG,
  FORMAT_SIZE,
} format_length_t;

static bool parse_format_number(const char **p, int *value) {
  *value = 0;
  while (**p >= '0' && **p <= '9') {
    int digit = **p - '0';
    if (*value > (INT_MAX - digit) / 10) return false;
    *value = *value * 10 + digit;
    (*p)++;
  }
  return true;
}

static const char* parse_format_spec(
  const char *format,
  int *width,
  int *precision,
  format_flags_t *flags
) {
  *width = 0;
  *precision = -1;
  *flags = (format_flags_t){0};
  const char *p = format;

  // Parse flags
  while (*p == '-' || *p == '+' || *p == ' ' || *p == '#' || *p == '0') {
    switch (*p) {
      case '-': flags->left_justify = true; break;
      case '0': flags->zero_pad = true; break;
      case '+': flags->show_sign = true; break;
      case ' ': flags->space_prefix = true; break;
      case '#': flags->alternate_form = true; break;
    }
    p++;
  }

  if (*p == '*') {
    flags->width_from_arg = true;
    p++;
  } else if (!parse_format_number(&p, width)) {
    return NULL;
  }

  if (*p == '.') {
    p++;
    if (*p == '*') {
      flags->precision_from_arg = true;
      p++;
    } else if (!parse_format_number(&p, precision)) {
      return NULL;
    }
  }

  return p;
}

static size_t int_to_str(unsigned long long value, char *buffer, int base, bool uppercase) {
  const char *digits = uppercase ? "0123456789ABCDEF" : "0123456789abcdef";
  char temp[32];
  size_t len = 0;
  do {
    temp[len++] = digits[value % base];
    value /= base;
  } while (value > 0);

  for (size_t i = 0; i < len; i++) {
    buffer[i] = temp[len - i - 1];
  }
  return len;
}

// Copy bytes or repeat a padding character, only in the writable part.
static void write_format_part(
  char *buffer, size_t capacity, size_t *pos, const char *str, size_t len, char pad
) {
  if (len > capacity - *pos) len = capacity - *pos;
  if (len > 0) {
    if (str) {
      memcpy(buffer + *pos, str, len);
    } else {
      memset(buffer + *pos, pad, len);
    }
    *pos += len;
  }
}

static int vsnprintf_impl(char *buffer, size_t buffsz, const char *format, va_list args) {
  if ((!buffer && buffsz > 0) || !format) return -1;

  size_t capacity = buffsz > 0 ? buffsz - 1 : 0;
  size_t pos = 0;
  int total_chars = 0;
  const char *p = format;

  while (*p) {
    if (*p != '%' || p[1] == '%') {
      if (*p == '%') p++;
      if (total_chars == INT_MAX) goto error;
      write_format_part(buffer, capacity, &pos, p++, 1, 0);
      total_chars++;
      continue;
    }

    int width, precision;
    format_flags_t flags;
    p = parse_format_spec(p + 1, &width, &precision, &flags);
    if (!p) goto error;

    format_length_t length = FORMAT_DEFAULT;
    if (*p == 'h') {
      p++;
      length = FORMAT_SHORT;
      if (*p == 'h') {
        p++;
        length = FORMAT_CHAR;
      }
    } else if (*p == 'l') {
      p++;
      length = FORMAT_LONG;
      if (*p == 'l') {
        p++;
        length = FORMAT_LONG_LONG;
      }
    } else if (*p == 'z') {
      p++;
      length = FORMAT_SIZE;
    }

    bool is_signed = *p == 'd' || *p == 'i';
    bool is_integer = is_signed || *p == 'u' || *p == 'o' || *p == 'x' || *p == 'X';
    if (!is_integer && (length != FORMAT_DEFAULT || (*p != 's' && *p != 'c' && *p != 'p'))) {
      goto error;
    }

    if (flags.width_from_arg) {
      width = va_arg(args, int);
      if (width == INT_MIN) goto error; // The field length would exceed INT_MAX.
      if (width < 0) {
        flags.left_justify = true;
        width = -width;
      }
    }
    if (flags.precision_from_arg) precision = va_arg(args, int);

    char temp_buf[32], prefix[2];
    const char *output_str = temp_buf;
    size_t len, prefix_len = 0, zero_len = 0;

    if (*p == 's') {
      output_str = va_arg(args, const char*);
      if (!output_str) output_str = "(null)";
      if (precision < 0) {
        len = strlen(output_str);
      } else {
        for (len = 0; len < (size_t)precision && output_str[len] != '\0'; len++) {}
      }
    } else if (*p == 'c') {
      temp_buf[0] = (char)(unsigned char)va_arg(args, int);
      len = 1;
    } else if (*p == 'p') {
      prefix[prefix_len++] = '0';
      prefix[prefix_len++] = 'x';
      len = int_to_str((uintptr_t)va_arg(args, void*), temp_buf, 16, false);
    } else {
      unsigned long long magnitude;
      if (is_signed) {
        long long value;
        switch (length) {
          case FORMAT_CHAR: value = (signed char)va_arg(args, int); break;
          case FORMAT_SHORT: value = (short)va_arg(args, int); break;
          // The Wasm headers define size_t as unsigned long.
          case FORMAT_SIZE:
          case FORMAT_LONG: value = va_arg(args, long); break;
          case FORMAT_LONG_LONG: value = va_arg(args, long long); break;
          default: value = va_arg(args, int); break;
        }
        magnitude = (unsigned long long)value;
        if (value < 0) {
          prefix[prefix_len++] = '-';
          magnitude = 0 - magnitude;
        } else if (flags.show_sign) {
          prefix[prefix_len++] = '+';
        } else if (flags.space_prefix) {
          prefix[prefix_len++] = ' ';
        }
      } else {
        switch (length) {
          case FORMAT_CHAR: magnitude = (unsigned char)va_arg(args, int); break;
          case FORMAT_SHORT: magnitude = (unsigned short)va_arg(args, int); break;
          case FORMAT_LONG: magnitude = va_arg(args, unsigned long); break;
          case FORMAT_LONG_LONG: magnitude = va_arg(args, unsigned long long); break;
          case FORMAT_SIZE: magnitude = va_arg(args, size_t); break;
          default: magnitude = va_arg(args, unsigned int); break;
        }
      }

      bool hex = *p == 'x' || *p == 'X';
      int base = hex ? 16 : *p == 'o' ? 8 : 10;
      len = magnitude == 0 && precision == 0 ? 0 : int_to_str(magnitude, temp_buf, base, *p == 'X');
      if (precision > 0 && (size_t)precision > len) {
        zero_len = (size_t)precision - len;
      }
      if (flags.alternate_form) {
        if (hex && magnitude != 0) {
          prefix[prefix_len++] = '0';
          prefix[prefix_len++] = *p;
        } else if (*p == 'o' && zero_len == 0 && (magnitude != 0 || len == 0)) {
          zero_len = 1;
        }
      }
    }

    size_t field_len = prefix_len + zero_len + len;
    size_t pad_len = (size_t)width > field_len ? (size_t)width - field_len : 0;
    if (field_len + pad_len > (size_t)(INT_MAX - total_chars)) goto error;
    total_chars += (int)(field_len + pad_len);

    if (!flags.left_justify && flags.zero_pad && (is_integer ? precision < 0 : *p == 'p')) {
      zero_len += pad_len;
      pad_len = 0;
    }
    if (!flags.left_justify) write_format_part(buffer, capacity, &pos, NULL, pad_len, ' ');
    write_format_part(buffer, capacity, &pos, prefix, prefix_len, 0);
    write_format_part(buffer, capacity, &pos, NULL, zero_len, '0');
    write_format_part(buffer, capacity, &pos, output_str, len, 0);
    if (flags.left_justify) write_format_part(buffer, capacity, &pos, NULL, pad_len, ' ');
    p++;
  }

  if (buffsz > 0) buffer[pos] = '\0';
  return total_chars;

error:
  if (buffsz > 0) buffer[pos] = '\0';
  return -1;
}

int snprintf(char *restrict buffer, size_t buffsz, const char *restrict format, ...) {
  va_list args;
  va_start(args, format);
  int result = vsnprintf_impl(buffer, buffsz, format, args);
  va_end(args);

  return result;
}

int vsnprintf(char *restrict buffer, size_t buffsz, const char *restrict format, va_list vlist) {
  return vsnprintf_impl(buffer, buffsz, format, vlist);
}

int fclose(FILE *stream) {
  return 0;
}

FILE* fdopen(int fd, const char *mode) {
  return 0;
}

int fputc(int c, FILE *stream) {
  return c;
}

int fputs(const char *restrict str, FILE *restrict stream) {
  return 0;
}

size_t fwrite(const void *restrict buffer, size_t size, size_t nmemb, FILE *restrict stream) {
  return size > 0 ? nmemb : 0;
}

int fprintf(FILE *restrict stream, const char *restrict format, ...) {
  return 0;
}
