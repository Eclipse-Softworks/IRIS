#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

typedef struct Tree {
    struct Tree* left;
    struct Tree* right;
} Tree;

static Tree* make_tree(int64_t depth) {
    Tree* node = (Tree*)malloc(sizeof(Tree));
    if (depth > 0) {
        node->left = make_tree(depth - 1);
        node->right = make_tree(depth - 1);
    } else {
        node->left = NULL;
        node->right = NULL;
    }
    return node;
}

static int64_t check_tree(const Tree* t) {
    if (!t->left) {
        return 1;
    }
    return 1 + check_tree(t->left) + check_tree(t->right);
}

static void free_tree(Tree* t) {
    if (t) {
        free_tree(t->left);
        free_tree(t->right);
        free(t);
    }
}

int main(void) {
    const int64_t min_depth = 4;
    const int64_t max_depth = 15;
    const int64_t stretch_depth = max_depth + 1;

    Tree* stretch = make_tree(stretch_depth);
    int64_t stretch_chk = check_tree(stretch);
    free_tree(stretch);

    Tree* long_lived = make_tree(max_depth);
    int64_t total_chk = 0;

    for (int64_t depth = min_depth; depth <= max_depth; depth += 2) {
        int64_t iterations = 1LL << (max_depth - depth + min_depth);
        int64_t check = 0;
        for (int64_t i = 0; i < iterations; i++) {
            Tree* t = make_tree(depth);
            check += check_tree(t);
            free_tree(t);
        }
        total_chk += check;
    }

    int64_t long_chk = check_tree(long_lived);
    free_tree(long_lived);

    printf("%lld\n%lld\n%lld\n",
           (long long)stretch_chk,
           (long long)total_chk,
           (long long)long_chk);
    return 0;
}
