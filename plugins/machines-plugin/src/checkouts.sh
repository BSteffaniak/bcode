# Prints the Git checkouts in the home directory, which is "." when it is one itself.
# Other tools' own ones are in hidden directories.
checkouts() (
    cd && find . -maxdepth 4 \( -name '.?*' ! -name .git -o -name target -o -name node_modules \) -prune \
        -o -name .git -print 2>/dev/null | sed 's|/\.git$||; s|^\./||'
)
