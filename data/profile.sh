# System software belongs to the root it is installed in (/usr/lib/recipe); on an
# A/B system that is the booted one. On a system without an A/B pair, software
# installed for this computer also lives in /var/lib/recipe. Both are on everyone's
# PATH, /var/lib/recipe first, and a user's own software wins.
# When a package's command hides a system one of the same name, Recipe says so once,
# on install ("NAME's 'CMD' now comes before /usr/bin/CMD on your PATH"), and
# 'recipe list' shows it.
case ":$PATH:" in *:/usr/lib/recipe/profile/bin:*) ;; *) PATH="/usr/lib/recipe/profile/bin:$PATH" ;; esac
if [ ! -f /usr/lib/recab/immutable ]; then
    case ":$PATH:" in *:/var/lib/recipe/profile/bin:*) ;; *) PATH="/var/lib/recipe/profile/bin:$PATH" ;; esac
fi
recipe_user_bin=
if [ "$(id -u)" -ne 0 ]; then recipe_user_bin="${XDG_DATA_HOME:-$HOME/.local/share}/recipe/profile/bin"; fi
if [ -n "$recipe_user_bin" ]; then case ":$PATH:" in *:"$recipe_user_bin":*) ;; *) PATH="$recipe_user_bin:$PATH" ;; esac; fi
export PATH
unset recipe_user_bin
