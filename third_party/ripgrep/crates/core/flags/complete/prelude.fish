# Tokenize the process without evaluating substitutions. Newlines can be
# part of a quoted argument, so use an array and NUL-delimited output.
function __rg_type_args
    set -l words
    commandline -pc | read -zat words
    if string length -q -- (commandline -ct)
        set -e words[-1]
    end
    set -l pending ''
    for word in $words[2..-1]
        if test -n "$pending"
            if contains -- "$pending" --type-add --type-clear
                printf '%s=%s\0' "$pending" "$word"
            end
            set pending ''
        else if test "$word" = --
            break
        else if string match -qr -- '!SEPARATE_VALUE!' "$word"
            set pending "$word"
        else if string match -qr -- '(?s)^(--no-config|--type-(add|clear)=.+)$' "$word"
            printf '%s\0' "$word"
        end
    end
end

# Usage: __rg_contains_opt LONG [SHORT]
function __rg_contains_opt --description 'Specialized __fish_contains_opt'
    set -l args (commandline -cpo) (commandline -ct)

    # Use the current file instead of extending its lifetime to the shell
    # session. --no-config disables it for this command line.
    if set -qx RIPGREP_CONFIG_PATH; and not contains -- --no-config (__rg_type_args | string split0)
        set -p args (
            cat -- "$RIPGREP_CONFIG_PATH" 2>/dev/null \
            | string trim \
            | string match -rv '^$|^#'
        )
    end

    if contains -- "--$argv[1]" $args
        return 0
    end

    if set -q argv[2]
        set -l short (string escape --style=regex -- "$argv[2]")
        if string match -qr -- "^-[^-]*$short" $args
            return 0
        end
    end

    return 1
end
