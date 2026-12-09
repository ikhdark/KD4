# Usage: __rg_contains_opt LONG [SHORT]
function __rg_contains_opt --description 'Specialized __fish_contains_opt'
    set -l args (commandline -cpo) (commandline -ct)

    # Use the current file instead of extending its lifetime to the shell
    # session. --no-config disables it for this command line.
    if not contains -- --no-config $args; and set -qx RIPGREP_CONFIG_PATH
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
